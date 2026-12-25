// SPDX-License-Identifier: GPL-3.0-or-later
//! The wave-C pages' backend with made-up data (Burn, Error correction,
//! Virtual drives, Tape capture, Create image, Settings, About, File
//! backup), for screenshots and tests: no device is opened, nothing is
//! burned, no timer is installed. The paths are those of a made-up user.
//!
//! Provenance: original code and made-up data.
#![forbid(unsafe_code)]

#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::atomic::{AtomicBool, Ordering};

#[allow(unused_imports)]
use super::demo::DemoBackend;
#[allow(unused_imports)]
use super::pages_c::{JobEvent, PagesC};

impl PagesC for DemoBackend {
    // ==== burn (begin) ====

    fn burn_targets(&self, usb: bool) -> Vec<crate::burn::Target> {
        std::thread::sleep(self.delay);
        demo_burn_targets(usb)
    }

    fn burn_dry_run(
        &self,
        r: &drivesalvage_appcore::burn::Request,
    ) -> Result<drivesalvage_appcore::burn::Plan, String> {
        std::thread::sleep(self.delay * 4);
        Ok(demo_burn_plan(r))
    }

    fn burn_write(
        &self,
        r: &drivesalvage_appcore::burn::Request,
        identity: &str,
        typed: &str,
        allowed: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::burn::Written, String> {
        demo_burn_write(r, identity, typed, allowed, self.delay, stop, ev)
    }
    // ==== burn (end) ====

    // ==== ecc (begin) ====
    fn ecc_find(&self, image: &Path) -> Option<PathBuf> {
        // The made-up images have their data next to them, except new ones.
        (!image.to_string_lossy().contains("new"))
            .then(|| drivesalvage_appcore::ecc::default_ecc_path(image))
    }

    fn ecc_exists(&self, p: &Path) -> bool {
        p.extension().is_some_and(|e| e == "ecc") && !p.to_string_lossy().contains("new")
    }

    fn ecc_run(
        &self,
        job: &crate::ecc::EccJob,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::ecc::Report, String> {
        demo_ecc_events(job, 1.0, self.delay, stop, ev)?;
        demo_ecc_report(job)
    }
    // ==== ecc (end) ====

    // ==== vdrives (begin) ====
    fn vdrives_status(
        &self,
    ) -> (
        Result<drivesalvage_appcore::vdrives::Status, String>,
        drivesalvage_appcore::vdrives::Unit,
    ) {
        std::thread::sleep(self.delay);
        (Ok(demo_vdrives()), demo_unit())
    }

    fn vdrives_act(&self, a: &crate::vdrives::VdAction) -> Result<String, String> {
        std::thread::sleep(self.delay);
        demo_vdrive_act(a)
    }
    // ==== vdrives (end) ====

    // ==== tape (begin) ====
    fn tape_camera(
        &self,
    ) -> (
        drivesalvage_appcore::tape::Camera,
        Option<Result<String, String>>,
    ) {
        std::thread::sleep(self.delay);
        (
            demo_tape_camera(),
            Some(Ok("Cassette inserted · stopped · 00:00:00:00".into())),
        )
    }

    fn tape_control(
        &self,
        what: drivesalvage_appcore::tape::Transport,
        _device: Option<&str>,
    ) -> Result<String, String> {
        use drivesalvage_appcore::tape::Transport as T;
        std::thread::sleep(self.delay);
        Ok(match what {
            T::Rewind => "Cassette inserted · rewinding",
            T::Play => "Cassette inserted · playing · 00:00:04:12",
            T::Pause => "Cassette inserted · paused · 00:00:04:12",
            T::Stop => "Cassette inserted · stopped · 00:00:04:12",
            T::FastForward => "Cassette inserted · fast forward",
        }
        .into())
    }

    fn tape_sim(&self) -> Option<String> {
        None
    }

    fn tape_parent(&self) -> PathBuf {
        PathBuf::from(DEMO_TAPES)
    }

    fn tape_next_name(&self, _parent: &Path) -> String {
        "tape03".into()
    }

    fn tape_ffmpeg(&self) -> bool {
        true
    }

    fn tape_open(&self, dir: &Path) -> Result<drivesalvage_appcore::tape::Project, String> {
        std::thread::sleep(self.delay);
        if dir.join("not-a-tape").exists() || dir.as_os_str().is_empty() {
            return Err(format!("{} is not a tape capture project", dir.display()));
        }
        Ok(demo_tape_project(dir, 25))
    }

    fn tape_capture(
        &self,
        o: &drivesalvage_appcore::tape::CaptureSettings,
        _device: Option<&str>,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(crate::tape::TapeEvent),
    ) -> Result<drivesalvage_appcore::tape::Outcome, String> {
        ev(crate::tape::TapeEvent::Step("Capture the tape".into()));
        let done = demo_tape_events(1.0, &mut |e| {
            ev(e);
            tape_wait(self.delay, stop)
        });
        Ok(demo_tape_outcome(&o.out, !done))
    }

    fn tape_recover(
        &self,
        dir: &Path,
        _passes: u32,
        _device: Option<&str>,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(crate::tape::TapeEvent),
    ) -> Result<drivesalvage_appcore::tape::Outcome, String> {
        use crate::tape::TapeEvent;
        use drivesalvage_appcore::tape::{self, Live, Outcome, Prog};
        ev(TapeEvent::Step("Recover damaged frames".into()));
        ev(TapeEvent::Live(Live::Status(
            "Playing scene 3 again from 00:03:51:10".into(),
        )));
        let mut stopped = false;
        for i in 1..=7u64 {
            ev(TapeEvent::Live(Live::Progress(Prog {
                frames: i * 3,
                seconds: 0.0,
                timecode: None,
                date: None,
                scene: 2,
                damaged: 25 - i * 3,
                lost_blocks: 0,
            })));
            if !tape_wait(self.delay, stop) {
                stopped = true;
                break;
            }
        }
        let (tone, verdict) = tape::recover_verdict(25, 4, stopped);
        Ok(Outcome {
            tone,
            verdict,
            project: Some(demo_tape_project(dir, 4)),
            detail: format!(
                "3 passes run; 21 frames fully repaired, 21 improved. {}",
                tape::RECOVER_AGAIN
            ),
        })
    }

    fn tape_convert(
        &self,
        dir: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(crate::tape::TapeEvent),
    ) -> Result<drivesalvage_appcore::tape::Outcome, String> {
        use crate::tape::TapeEvent;
        use drivesalvage_appcore::tape::{self, Live, Outcome};
        ev(TapeEvent::Step("Make MP4 copies".into()));
        let mut made = 0;
        for job in 1..=4u64 {
            for k in 0..3 {
                ev(TapeEvent::Live(Live::Convert {
                    job,
                    jobs: 4,
                    file: format!("scene-{job:03}.dv"),
                    done: k as f64 * 20.0,
                    total: 60.0,
                }));
                if !tape_wait(self.delay, stop) {
                    let (tone, verdict) = tape::convert_verdict(made, 0, 0, true);
                    return Ok(Outcome {
                        tone,
                        verdict,
                        project: None,
                        detail: format!("In {}", dir.join("mp4").display()),
                    });
                }
            }
            made += 1;
        }
        let (tone, verdict) = tape::convert_verdict(made, 0, 0, false);
        Ok(Outcome {
            tone,
            verdict,
            project: None,
            detail: format!("In {}", dir.join("mp4").display()),
        })
    }

    // ==== tape (end) ====

    // ==== create (begin) ====

    fn create_preview(
        &self,
        o: &drivesalvage_appcore::images::MasterOptions,
    ) -> Result<String, String> {
        std::thread::sleep(self.delay);
        demo_create_preview(o)
    }

    fn create_run(
        &self,
        o: &drivesalvage_appcore::images::MasterOptions,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::images::Report, String> {
        let layout = demo_create_preview(o)?;
        let steps = [
            "Reading the folder: 214 files in 18 folders",
            "Writing the ISO 9660 and Joliet directories",
            "Writing the file data",
            "Writing the volume descriptors",
        ];
        for (i, s) in steps.iter().enumerate() {
            if stop.load(Ordering::Relaxed) {
                return Err("Stopped: the unfinished image was removed".into());
            }
            ev(JobEvent::Fraction(
                Some(i as f64 / steps.len() as f64),
                (*s).into(),
            ));
            std::thread::sleep(self.delay * 3);
        }
        Ok(drivesalvage_appcore::images::Report {
            ok: true,
            verdict: format!("Created {}", o.output.display()),
            text: layout,
        })
    }
    // ==== create (end) ====

    // ==== settings (begin) ====
    fn alerts_load(&self) -> Result<drivesalvage_appcore::alerts::Form, String> {
        std::thread::sleep(self.delay);
        Ok(demo_alerts())
    }

    fn alerts_set(&self, key: &str, value: &str) -> Result<(), String> {
        // As appcore: a channel cannot be switched on without its fields.
        if key == "webhook.enabled" && value == "true" {
            return Err("Fill in the webhook address first".into());
        }
        Ok(())
    }

    fn alerts_secret(&self, _name: &str, _value: &str) -> Result<(), String> {
        Ok(())
    }

    fn alerts_test(&self) -> Result<(bool, String), String> {
        std::thread::sleep(self.delay);
        Ok((true, "Desktop notification: sent\nntfy: sent".into()))
    }

    fn service_state(&self) -> (bool, bool) {
        (false, false)
    }

    fn service_set(&self, on: bool, library: Option<&Path>, _names: bool) -> Result<(), String> {
        if on && library.is_none() {
            return Err("Choose the library folder first: the service archives into it".into());
        }
        Ok(())
    }

    // ==== settings (end) ====

    // ==== about (begin) ====
    fn about_bundle(
        &self,
        parent: &Path,
        stamp: &str,
        _version: &str,
        _settings: Option<&Path>,
        _drives: &[String],
    ) -> Result<(PathBuf, Vec<String>), String> {
        std::thread::sleep(self.delay);
        if parent.starts_with("/proc") {
            return Err(format!("Cannot create a folder in {}", parent.display()));
        }
        Ok((
            parent.join(format!("drivesalvage-diagnostics-{stamp}")),
            [
                "version.txt",
                "settings.json",
                "alerts.txt",
                "drives.txt",
                "jobs.txt",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        ))
    }

    // ==== about (end) ====

    // ==== fbackup (begin) ====
    fn fb_jobs(&self) -> Vec<fb::JobRow> {
        std::thread::sleep(self.delay);
        demo_fb_jobs()
    }

    fn fb_snapshots(
        &self,
        repo: &Path,
        job: &str,
    ) -> Result<(Vec<fb::SnapshotRow>, Vec<String>), String> {
        std::thread::sleep(self.delay);
        demo_fb_snapshots(repo, job)
    }

    fn fb_run(
        &self,
        job: &str,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<fb::Ran, String> {
        let done = demo_fb_steps(self, 1.0, stop, ev, |f| {
            format!(
                "{} files, {} ({} new)",
                (f * 1840.0) as u64,
                fb_bytes((f * 2.1e9) as u64),
                fb_bytes((f * 3.4e7) as u64)
            )
        });
        Ok(demo_fb_ran(job, done))
    }

    fn fb_restore(
        &self,
        repo: &Path,
        snapshot: &str,
        paths: &[String],
        target: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<fb::Restored, String> {
        // Nothing is written: the demo only says what a restore would (it
        // looks at the folder, as the real one does).
        if let Some(p) = fb::restore_target_problem(target) {
            return Err(p);
        }
        ev(JobEvent::Step(format!(
            "Restoring into {}",
            target.display()
        )));
        if !demo_fb_steps(self, 1.0, stop, ev, |f| {
            format!(
                "{} files, {}",
                (f * 1840.0) as u64,
                fb_bytes((f * 2.1e9) as u64)
            )
        }) {
            return Err("stopped".into());
        }
        Ok(demo_fb_restored(repo, snapshot, paths, target))
    }

    fn fb_check(
        &self,
        _repo: &Path,
        full: bool,
        repair: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<fb::Verified, String> {
        if !demo_fb_steps(self, 1.0, stop, ev, |f| {
            format!("packs: {} of 412", (f * 412.0) as u64)
        }) {
            return Err("stopped".into());
        }
        Ok(demo_fb_verified(full, repair))
    }

    fn fb_prune(
        &self,
        repo: &Path,
        job: &str,
        policy: fb::Policy,
        dry_run: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<fb::Pruned, String> {
        if policy.is_empty() {
            return Err("give at least one keep rule (prune never removes every snapshot)".into());
        }
        if !demo_fb_steps(self, 1.0, stop, ev, |f| {
            format!("scan: {} of 6", (f * 6.0) as u64)
        }) {
            return Err("stopped".into());
        }
        Ok(demo_fb_pruned(repo, job, policy, dry_run))
    }

    fn fb_schedule(&self, job: &str, on: bool) -> Result<Option<fb::JobRow>, String> {
        std::thread::sleep(self.delay);
        // Made up: no timer is written or switched.
        Ok(demo_fb_jobs()
            .into_iter()
            .find(|r| r.name == job)
            .map(|mut r| {
                r.schedule_on = on;
                r.schedule_installed = true;
                r.schedule = if on { "daily".into() } else { "manual".into() };
                r.next_run = on.then(|| "2026-12-24 00:00".into());
                r
            }))
    }

    fn fb_add_job(&self, n: &fb::NewJob) -> Result<fb::JobRow, String> {
        std::thread::sleep(self.delay);
        if let Some(p) = fb::new_job_problem(n) {
            return Err(p);
        }
        // Made up: nothing is saved.
        Ok(fb::JobRow {
            name: n.name.trim().to_owned(),
            repo: n.repo.display().to_string(),
            sources: n.paths.iter().map(|p| p.display().to_string()).collect(),
            schedule: "manual".into(),
            schedule_on: false,
            last_run: None,
            last_result: None,
            next_run: None,
            health: "never",
            message: "not run yet".into(),
            files: 0,
            bytes: 0,
            schedule_installed: false,
            keep: None,
            exclude: fb::clean_patterns(&n.exclude),
        })
    }

    fn fb_ls(&self, repo: &Path, snapshot: &str, path: &str) -> Result<Vec<fb::SnapEntry>, String> {
        std::thread::sleep(self.delay);
        if repo != Path::new(DEMO_FB_REPO) {
            return Err(format!("The repository {} is not there", repo.display()));
        }
        demo_fb_ls(snapshot, path)
    }

    fn fb_edit_job(&self, f: &fb::JobForm) -> Result<fb::JobRow, String> {
        std::thread::sleep(self.delay);
        if let Some(p) = fb::job_form_problem(f) {
            return Err(p);
        }
        // Made up: nothing is saved.
        let mut r = demo_fb_jobs()
            .into_iter()
            .find(|r| r.name == f.name)
            .ok_or_else(|| format!("no backup job '{}'", f.name))?;
        r.repo = f.repo.display().to_string();
        r.sources = f.paths.iter().map(|p| p.display().to_string()).collect();
        r.exclude = fb::clean_patterns(&f.exclude);
        r.keep = f.keep;
        Ok(r)
    }

    fn fb_set_keep(&self, job: &str, keep: Option<fb::Policy>) -> Result<fb::JobRow, String> {
        std::thread::sleep(self.delay);
        let mut r = demo_fb_jobs()
            .into_iter()
            .find(|r| r.name == job)
            .ok_or_else(|| format!("no backup job '{job}'"))?;
        r.keep = keep.filter(|p| !p.is_empty());
        Ok(r)
    }

    fn fb_delete_job(&self, job: &str) -> Result<fb::Deleted, String> {
        std::thread::sleep(self.delay);
        // Made up: nothing is deleted, and never a repository.
        let r = demo_fb_jobs()
            .into_iter()
            .find(|r| r.name == job)
            .ok_or_else(|| format!("no backup job '{job}'"))?;
        Ok(fb::Deleted {
            job: r.name,
            repo: r.repo,
            timer_removed: r.schedule_installed,
        })
    }

    // ==== fbackup (end) ====
}

// Helpers of the pages' sections (free functions, demo data).

// ==== burn helpers (begin) ====

/// The made-up recorders (the demo drives) and one USB stick.
pub fn demo_burn_targets(usb: bool) -> Vec<crate::burn::Target> {
    if usb {
        vec![crate::burn::Target {
            node: "/dev/sdx".into(),
            title: "USB Flash Disk (sdx, 16.0 GB, USB)".into(),
            db_offset: None,
        }]
    } else {
        vec![
            crate::burn::Target {
                node: "/dev/sr1".into(),
                title: "DSTEST Virtual BD-RE (/dev/sr1)".into(),
                db_offset: Some((6, "DSTEST Virtual BD-RE".into())),
            },
            crate::burn::Target {
                node: "/dev/sr2".into(),
                title: "DSTEST Virtual DVD-RW (/dev/sr2)".into(),
                db_offset: None,
            },
        ]
    }
}

/// The made-up dry run: a blank CD-R in /dev/sr1; a DVD-RW holding data
/// in /dev/sr2 (refused without Erase); a stick with one warning.
pub fn demo_burn_plan(r: &drivesalvage_appcore::burn::Request) -> drivesalvage_appcore::burn::Plan {
    use drivesalvage_appcore::burn::{Plan, Request};
    match r {
        Request::Usb { image, .. } => Plan {
            ok: true,
            identity: Some("USB-4C531001:16GB".into()),
            target: "USB Flash Disk (/dev/sdx) · 16.0 GB, USB".into(),
            lines: vec![
                format!(
                    "The image {} (1.2 GB) is written from the start of the disk",
                    image
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                "The 14.8 GB after it are left as they are".into(),
            ],
            overwrite: Some(drivesalvage_appcore::burn::Overwrite {
                device: "/dev/sdx".into(),
                name: "USB Flash Disk".into(),
                size_bytes: 16_000_000_000,
                write_bytes: 1_200_000_000,
            }),
            checks: vec![
                (true, false, "whole disk: sdx, not a partition".into()),
                (
                    true,
                    false,
                    "not a system disk: nothing of the running system is on it".into(),
                ),
                (
                    true,
                    true,
                    "storage signatures: a FAT file system (it is overwritten)".into(),
                ),
            ],
            needs_erase: false,
            error: None,
        },
        Request::Disc {
            device,
            source,
            simulate,
            erase,
            multisession,
            write_offset,
            ..
        } => {
            if device.as_path() == Path::new("/dev/sr2") && !erase {
                return Plan {
                    ok: false,
                    identity: Some("DSTEST0002:DVD-RW".into()),
                    target: "DSTEST Virtual DVD-RW · DVD-RW, rewritable, holds data".into(),
                    lines: Vec::new(),
                    checks: Vec::new(),
                    needs_erase: true,
                    error: Some("this erases the disc's data: add --erase".into()),
                    overwrite: None,
                };
            }
            let audio = source
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("cue"));
            let mut lines = if audio {
                vec![
                    "Track 1: audio, 4 min 12 s (18900 blocks) · “Morning”".to_string(),
                    "Track 2: audio, 3 min 48 s (17100 blocks) · “Harbour”".into(),
                    "Track 3: audio, 5 min 02 s (22650 blocks) · “Last light”".into(),
                    format!(
                        "Write 120.1 MB of 737.0 MB free (58650 of 359847 blocks), session at once{} · with CD-TEXT",
                        if *simulate { " · test write only: nothing is recorded" } else { "" }
                    ),
                ]
            } else {
                vec![
                    "Track 1: data, 412.3 MB (201318 blocks)".to_string(),
                    format!(
                        "Write 412.3 MB of 737.0 MB free (201318 of 359847 blocks), track at once{}",
                        if *simulate { " · test write only: nothing is recorded" } else { "" }
                    ),
                ]
            };
            lines.push(
                if *multisession {
                    "The disc stays appendable: more can be added later"
                } else {
                    "The disc is finalized: nothing can be added later"
                }
                .into(),
            );
            if audio {
                lines.push(match write_offset.as_deref() {
                    Some("auto") => {
                        "Audio shifted by the drive's write offset, +6 samples (drive database)"
                            .into()
                    }
                    Some(n) => format!("Audio shifted by {n} samples"),
                    None => "Audio written without write offset correction".into(),
                });
            }
            Plan {
                ok: true,
                identity: Some(if device.as_path() == Path::new("/dev/sr2") {
                    "DSTEST0002:DVD-RW".into()
                } else {
                    "DSTEST0001:CD-R".into()
                }),
                target: if device.as_path() == Path::new("/dev/sr2") {
                    "DSTEST Virtual DVD-RW · DVD-RW, rewritable, holds data (erased first)".into()
                } else {
                    "DSTEST Virtual BD-RE · CD-R, blank".into()
                },
                lines,
                checks: Vec::new(),
                needs_erase: false,
                error: None,
                overwrite: None,
            }
        }
    }
}

/// The made-up write: the command's phases with progress, then the
/// read-back. Refused like the real one without the Writing setting or
/// the typed identity.
#[allow(clippy::too_many_arguments)]
pub fn demo_burn_write(
    r: &drivesalvage_appcore::burn::Request,
    identity: &str,
    typed: &str,
    allowed: bool,
    delay: std::time::Duration,
    stop: &AtomicBool,
    ev: &mut dyn FnMut(JobEvent),
) -> Result<drivesalvage_appcore::burn::Written, String> {
    use drivesalvage_appcore::burn::{confirmed, Request, Written};
    if !allowed {
        return Err("Writing is off in Settings: nothing written".into());
    }
    if !confirmed(identity, typed) {
        return Err(format!(
            "The typed text does not match {identity}: nothing written"
        ));
    }
    let (usb, simulate, verify) = match r {
        Request::Usb { verify, .. } => (true, false, *verify),
        Request::Disc {
            simulate, verify, ..
        } => (false, *simulate, *verify && !*simulate),
    };
    ev(JobEvent::Step(
        if usb { "Write image" } else { "Burn" }.into(),
    ));
    if !usb {
        ev(JobEvent::Fraction(
            None,
            "Calibrating the laser: power calibration".into(),
        ));
        std::thread::sleep(delay * 2);
    }
    let total = 201_318u64;
    for i in 0..=20u64 {
        if stop.load(Ordering::Relaxed) {
            let done = total * i / 20;
            return Ok(Written {
                ok: false,
                stopped: true,
                verdict: format!(
                    "Stopped after {} of 412.3 MB ({}%). The files written so far are incomplete.",
                    drivesalvage_appcore::human::bytes(done * 2048),
                    i * 5
                ),
                result: serde_json::Value::Null,
            });
        }
        let done = total * i / 20;
        ev(JobEvent::Fraction(
            Some(i as f64 / 20.0),
            format!("Writing: {done} of {total} blocks ({} %)", i * 5),
        ));
        std::thread::sleep(delay);
    }
    if !usb {
        ev(JobEvent::Fraction(
            Some(1.0),
            "Closing: finalizing the disc".into(),
        ));
    }
    if verify {
        for i in 0..=10u64 {
            ev(JobEvent::Fraction(
                Some(i as f64 / 10.0),
                format!(
                    "Reading back and comparing: {} of {total} blocks",
                    total * i / 10
                ),
            ));
            std::thread::sleep(delay);
        }
    }
    let verdict = if simulate {
        "Test write finished: nothing was recorded.".to_string()
    } else if usb {
        "Written and read back: every block matches the image".into()
    } else if verify {
        "Burned 412.3 MB and read back: every block matches the source. The CD-R is now finalized: nothing more can be written.".into()
    } else {
        "Burned 412.3 MB (not read back). The CD-R is now finalized: nothing more can be written."
            .into()
    };
    Ok(Written {
        ok: true,
        stopped: false,
        verdict,
        result: serde_json::Value::Null,
    })
}

/// A made-up burn whose read-back does not match (screenshots).
pub fn demo_burn_mismatch() -> drivesalvage_appcore::burn::Written {
    drivesalvage_appcore::burn::Written {
        ok: false,
        stopped: false,
        verdict: "Burned, but the disc does not match the source: 24 blocks differ, 112 cannot be read. The CD-R is now finalized: nothing more can be written.".into(),
        result: serde_json::Value::Null,
    }
}
// ==== burn helpers (end) ====

// ==== ecc helpers (begin) ====

/// The made-up user's images (as on the Images page).
pub const DEMO_ECC_IMAGE: &str = "/home/user/Images/holiday.iso";

/// The steps and progress of a made-up ECC job, up to `until` (0..1);
/// `Err` when stopped.
pub fn demo_ecc_events(
    job: &crate::ecc::EccJob,
    until: f64,
    delay: std::time::Duration,
    stop: &AtomicBool,
    ev: &mut dyn FnMut(JobEvent),
) -> Result<(), String> {
    use crate::ecc::EccJob;
    let (step, phase) = match job {
        EccJob::Create { .. } => (
            "Create error-correction data",
            "Computing error-correction data",
        ),
        EccJob::Augment { .. } => ("Augment image", "Computing error-correction data"),
        EccJob::Verify { .. } => ("Verify with error-correction data", "Checking blocks"),
        EccJob::Repair { .. } => ("Repair with error-correction data", "Repairing"),
        EccJob::Project { .. } => ("Repair project with error-correction data", "Repairing"),
    };
    ev(JobEvent::Step(step.into()));
    let n = 20;
    for i in 0..=n {
        let f = i as f64 / n as f64;
        if f > until {
            break;
        }
        if stop.load(Ordering::Relaxed) {
            return Err("Cancelled; no partial file was kept".into());
        }
        std::thread::sleep(delay);
        ev(JobEvent::Fraction(
            Some(f),
            format!("{phase}: {} of 312 blocks", (f * 312.0) as u64),
        ));
    }
    Ok(())
}

/// The made-up outcome of an ECC job: the holiday disc's image has 12
/// damaged blocks that the data repairs.
pub fn demo_ecc_report(
    job: &crate::ecc::EccJob,
) -> Result<drivesalvage_appcore::ecc::Report, String> {
    use crate::ecc::EccJob;
    use drivesalvage_appcore::ecc::Report;
    let details = |extra: &str| {
        format!(
            "Image: {DEMO_ECC_IMAGE}\nECC data: {DEMO_ECC_IMAGE}.ecc\nBlocks: 300 good of 312{extra}"
        )
    };
    let r = |ok: bool, verdict: &str, details: String, output: Option<&PathBuf>| Report {
        ok,
        verdict: verdict.into(),
        details,
        output: output.cloned(),
        result: serde_json::Value::Null,
    };
    Ok(match job {
        EccJob::Verify { image, .. } if image.to_string_lossy().contains("repaired") => r(
            true,
            "Every block checks out (312 blocks)",
            "Blocks: 312 good of 312".into(),
            None,
        ),
        EccJob::Verify { .. } => r(
            false,
            "12 of 312 blocks damaged; all can be repaired",
            details("\nDamaged: 9 checksum errors, 0 missing (image too short), 3 unread (map)"),
            None,
        ),
        EccJob::Repair { out, .. } => r(
            true,
            "Repaired 12 blocks; the image checks out",
            format!(
                "{}\nOutput: {}\nImage digest: matches the protected image",
                details(
                    "\nDamaged: 9 checksum errors, 0 missing (image too short), 3 unread (map)"
                ),
                out.display()
            ),
            Some(out),
        ),
        EccJob::Create { out, .. } => r(
            true,
            "Error-correction data saved (14.3 % extra, repairs up to 12.5 % of the image)",
            format!(
                "Image: {DEMO_ECC_IMAGE}\nECC data: {}\nSize: 91.4 MB",
                out.display()
            ),
            Some(out),
        ),
        EccJob::Augment { out, .. } => r(
            true,
            "Image with built-in error correction saved (40 roots, 18.9 % extra); burn it as is",
            format!("Image: {DEMO_ECC_IMAGE}\nOutput: {}", out.display()),
            Some(out),
        ),
        EccJob::Project { .. } => r(
            true,
            "64 unreadable sectors rebuilt from the error-correction data (re-export the project)",
            "Project: /home/user/Backups/HOLIDAY_2024-20261222-101500/disc.dsr".into(),
            None,
        ),
    })
}
// ==== ecc helpers (end) ====

// ==== vdrives helpers (begin) ====

/// The made-up user's virtual drives: the holiday disc ready, a drive with
/// its tray open, and a data view mounted in the file manager.
pub fn demo_vdrives() -> drivesalvage_appcore::vdrives::Status {
    use drivesalvage_appcore::vdrives::{Drive, Status, View};
    Status {
        daemon: true,
        drives: vec![
            Drive {
                number: 0,
                block: Some("/dev/sr4".into()),
                generic: Some("/dev/sg6".into()),
                image: "/home/user/Images/holiday.iso".into(),
                vendor: "DSTEST".into(),
                state: "DVD-ROM ready, 2294912 sectors".into(),
                ready: true,
                ..Drive::default()
            },
            Drive {
                number: 1,
                block: Some("/dev/sr5".into()),
                generic: Some("/dev/sg7".into()),
                image: "/home/user/Backups/HOLIDAY_2024-20261222-101500/disc.dsr".into(),
                vendor: "DSTEST".into(),
                state: "DVD-ROM ready, 2294912 sectors, in use (tray locked)".into(),
                ready: true,
                locked: true,
                replay: Some("disc.dsr (15064 unreadable sectors)".into()),
                ..Drive::default()
            },
            Drive {
                number: 2,
                block: Some("/dev/sr6".into()),
                image: "/home/user/Images/music.cue".into(),
                vendor: "DSTEST".into(),
                state: "tray open".into(),
                tray_open: true,
                ..Drive::default()
            },
        ],
        views: vec![View {
            id: 1,
            file: "/run/user/1000/drivesalvage/data/1/track01.iso".into(),
            image: "/home/user/Images/holiday.iso".into(),
            track: "track 1, 2294912 sectors".into(),
            replay: None,
            attached: vec![("/dev/loop7".into(), vec!["/media/user/HOLIDAY_2024".into()])],
            error: None,
        }],
    }
}

/// A drive whose image went away (the problems state).
pub fn demo_vdrives_broken() -> drivesalvage_appcore::vdrives::Status {
    let mut s = demo_vdrives();
    if let Some(d) = s.drives.get_mut(2) {
        d.state = "not running".into();
        d.tray_open = false;
        d.error = Some("cannot open /home/user/Images/music.cue: No such file or directory".into());
    }
    s
}

pub fn demo_unit() -> drivesalvage_appcore::vdrives::Unit {
    drivesalvage_appcore::vdrives::Unit {
        installed: true,
        enabled: false,
        active: false,
    }
}

/// The made-up answers of the service. An image named `broken…` fails the
/// way a missing vhba module does.
pub fn demo_vdrive_act(a: &crate::vdrives::VdAction) -> Result<String, String> {
    use crate::vdrives::VdAction;
    use drivesalvage_appcore::vdrives::explain;
    Ok(match a {
        VdAction::Mount(s) | VdAction::DataMount(s)
            if s.image.to_string_lossy().contains("broken") =>
        {
            return Err(explain(
                "cannot create a virtual drive: /dev/vhba_ctl does not exist",
            ))
        }
        VdAction::Mount(_) => "Drive 3 is /dev/sr7".into(),
        VdAction::DataMount(_) => "The files are at /media/user/HOLIDAY_2024 (read-only)".into(),
        VdAction::Load(n, Some(_)) => format!("Drive {n}: disc loaded"),
        VdAction::Load(n, None) => format!("Drive {n}: tray closed"),
        VdAction::Eject(n) => format!("Drive {n}: ejected"),
        VdAction::Unmount(n) => format!("Drive {n} removed"),
        VdAction::DataUnmount(n) => format!("Data view {n} removed"),
        VdAction::DaemonStart => "The vdrive daemon is running".into(),
        VdAction::DaemonStop => {
            "The vdrive daemon stopped; your drives come back at its next start".into()
        }
        VdAction::SetUnit(true) => "Virtual drives now start at login".into(),
        VdAction::SetUnit(false) => "Virtual drives no longer start at login".into(),
    })
}
// ==== vdrives helpers (end) ====

// ==== tape helpers (begin) ====

/// The made-up user's tape folder.
pub const DEMO_TAPES: &str = "/home/user/Videos/Tapes";

/// Wait `delay` unless stopped; false when stopped.
fn tape_wait(delay: std::time::Duration, stop: &AtomicBool) -> bool {
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
    !stop.load(Ordering::Relaxed)
}

/// The made-up camcorder.
pub fn demo_tape_camera() -> drivesalvage_appcore::tape::Camera {
    drivesalvage_appcore::tape::Camera::Found(drivesalvage_appcore::tape::Found {
        path: "/dev/fw1".into(),
        vendor: Some("Sony".into()),
        model: Some("DCR-TRV900E".into()),
        subunits: vec!["tape recorder/player".into(), "camera".into()],
        simulated: false,
        others: 0,
    })
}

/// A computer without a FireWire card.
pub fn demo_no_firewire() -> drivesalvage_appcore::tape::Camera {
    drivesalvage_appcore::tape::Camera::NoController {
        hints: vec![
            "No /dev/fw* device: the kernel has no FireWire controller (the firewire-ohci driver is not loaded or no card is fitted).".into(),
        ],
    }
}

/// A card without a camera.
pub fn demo_no_camera() -> drivesalvage_appcore::tape::Camera {
    drivesalvage_appcore::tape::Camera::NoCamera {
        hints: vec!["The FireWire card is node /dev/fw0; no AV/C tape subunit answered.".into()],
    }
}

/// The made-up tape: (recording date, seconds, damaged frames).
const DEMO_SCENES: [(&str, f64, u64); 4] = [
    ("2004-07-14 15:32", 84.0, 0),
    ("2004-07-14 16:05", 41.2, 0),
    ("2004-07-17 10:12", 126.4, 25),
    ("2004-08-01 19:48", 63.0, 0),
];

fn demo_scene_rows(damaged_3: u64, upto: usize) -> Vec<drivesalvage_appcore::tape::SceneRow> {
    DEMO_SCENES
        .iter()
        .take(upto)
        .enumerate()
        .map(
            |(n, (date, secs, dmg))| drivesalvage_appcore::tape::SceneRow {
                n: n as u32,
                file: format!("scene-{:03}.dv", n + 1),
                date: Some((*date).into()),
                frames: (secs * 25.0) as u64,
                seconds: *secs,
                damaged: if *dmg > 0 { damaged_3 } else { 0 },
                open: false,
            },
        )
        .collect()
}

/// A made-up project in `dir` whose third scene has `damaged` damaged
/// frames.
pub fn demo_tape_project(dir: &Path, damaged: u64) -> drivesalvage_appcore::tape::Project {
    let scenes = demo_scene_rows(damaged, DEMO_SCENES.len());
    drivesalvage_appcore::tape::Project {
        dir: dir.to_owned(),
        frames: scenes.iter().map(|s| s.frames).sum(),
        seconds: scenes.iter().map(|s| s.seconds).sum(),
        damaged,
        passes: if damaged == 25 { 1 } else { 2 },
        camera: Some("Sony DCR-TRV900E".into()),
        scenes,
    }
}

/// The capture's outcome (`stopped`: after the second scene).
pub fn demo_tape_outcome(dir: &Path, stopped: bool) -> drivesalvage_appcore::tape::Outcome {
    let mut p = demo_tape_project(dir, 25);
    if stopped {
        p.scenes.truncate(2);
        p.damaged = 0;
        p.frames = p.scenes.iter().map(|s| s.frames).sum();
        p.seconds = p.scenes.iter().map(|s| s.seconds).sum();
    }
    let (tone, verdict) = drivesalvage_appcore::tape::capture_verdict(&p.scenes, stopped);
    drivesalvage_appcore::tape::Outcome {
        tone,
        verdict,
        detail: if stopped {
            "Stopped by you; the scenes so far are saved.".into()
        } else {
            "The tape ended: 10 s of blank tape after the last recording.".into()
        },
        project: Some(p),
    }
}

/// The live lines of a made-up capture up to `until` (0..1 of the tape);
/// `ev` returns false to stop. Returns whether the tape was played to the
/// end.
pub fn demo_tape_events(until: f64, ev: &mut dyn FnMut(crate::tape::TapeEvent) -> bool) -> bool {
    use crate::tape::TapeEvent;
    use drivesalvage_appcore::tape::{Live, Prog};
    if !ev(TapeEvent::Live(Live::Status("Rewinding the tape".into()))) {
        return false;
    }
    if !ev(TapeEvent::Live(Live::Status(
        "Playing and capturing".into(),
    ))) {
        return false;
    }
    let total: f64 = DEMO_SCENES.iter().map(|s| s.1).sum();
    let (mut secs, mut damaged) = (0.0f64, 0u64);
    for (n, (date, len, dmg)) in DEMO_SCENES.iter().enumerate() {
        if secs / total >= until {
            return false;
        }
        let scene = TapeEvent::Live(Live::Scene {
            n: n as u32,
            file: format!("scene-{:03}.dv", n + 1),
            date: Some((*date).into()),
        });
        if !ev(scene) {
            return false;
        }
        if *dmg > 0
            && !ev(TapeEvent::Live(Live::Warning(
                "Dropouts at 00:03:51:10: 25 frames damaged (the camera concealed them)".into(),
            )))
        {
            return false;
        }
        for k in 1..=4 {
            let s = secs + len * k as f64 / 4.0;
            if s / total > until {
                return false;
            }
            let d = damaged + dmg * k / 4;
            let frames = (s * 25.0) as u64;
            let p = Prog {
                frames,
                seconds: s,
                timecode: Some(format!(
                    "00:{:02}:{:02}:{:02}",
                    (s as u64) / 60,
                    (s as u64) % 60,
                    frames % 25
                )),
                date: Some((*date).into()),
                scene: n as u64,
                damaged: d,
                lost_blocks: d * 3,
            };
            if !ev(TapeEvent::Live(Live::Progress(p))) {
                return false;
            }
        }
        secs += len;
        damaged += dmg;
    }
    true
}

// ==== tape helpers (end) ====

// ==== create helpers (begin) ====

/// The made-up layout of a folder (a folder whose name says "missing"
/// cannot be read).
pub fn demo_create_preview(
    o: &drivesalvage_appcore::images::MasterOptions,
) -> Result<String, String> {
    if o.folder.to_string_lossy().contains("missing") {
        return Err(format!(
            "{}: No such file or directory: choose a folder that exists",
            o.folder.display()
        ));
    }
    if o.volid.len() > 32 {
        return Err("The volume name is longer than 32 characters".into());
    }
    let mut fs = vec![format!("ISO 9660 level {}", o.iso_level)];
    if o.joliet {
        fs.push("Joliet".into());
    }
    if o.rock_ridge {
        fs.push("Rock Ridge".into());
    }
    if let Some(u) = &o.udf {
        fs.push(format!(
            "UDF {u}{}",
            if o.bridge { " (bridge)" } else { "" }
        ));
    }
    let mut t = format!(
        "Volume  {}\nFormat  {}\nSystems {}\nFiles   214 in 18 folders, 1.21 GB\nImage   1.21 GB (632 118 blocks of 2048 bytes)\n",
        if o.volid.is_empty() { "(none)" } else { o.volid.as_str() },
        if o.cue { "BIN/CUE (one Mode 1 track)" } else { "ISO" },
        fs.join(", ")
    );
    if o.boot_bios.is_some() || o.boot_efi.is_some() {
        t.push_str(&format!(
            "Boot    El Torito:{}{}\n",
            if o.boot_bios.is_some() { " BIOS" } else { "" },
            if o.boot_efi.is_some() { " UEFI" } else { "" }
        ));
    }
    if let Some(h) = &o.hybrid {
        t.push_str(&format!("Hybrid  {} partition table\n", h.to_uppercase()));
    }
    t.push_str(&format!(
        "Dates   {}\n\n/DCIM/2024/  148 files\n/DCIM/2025/   52 files\n/Documents/   14 files\n",
        o.date.as_deref().unwrap_or("now")
    ));
    Ok(t)
}
// ==== create helpers (end) ====

// ==== settings helpers (begin) ====

/// The made-up alert settings: desktop notifications and ntfy on.
pub fn demo_alerts() -> drivesalvage_appcore::alerts::Form {
    drivesalvage_appcore::alerts::Form {
        desktop: true,
        ntfy: true,
        ntfy_server: "https://ntfy.sh".into(),
        ntfy_topic: "my-drivesalvage-alerts".into(),
        email_port: 587,
        ..Default::default()
    }
}

// ==== settings helpers (end) ====

// ==== about helpers (begin) ====

// ==== about helpers (end) ====

// ==== fbackup helpers (begin) ====
use drivesalvage_appcore::filebackup as fb;
use drivesalvage_appcore::human::bytes as fb_bytes;

/// The made-up user's backup disk.
pub const DEMO_FB_REPO: &str = "/media/user/Backup/repo";

fn demo_fb_job(
    name: &str,
    health: &'static str,
    message: &str,
    sources: &[&str],
    last: Option<(&str, &str)>,
    schedule: Option<&str>,
) -> fb::JobRow {
    fb::JobRow {
        name: name.into(),
        repo: if name == "music" {
            "/media/user/Backup2/repo".into()
        } else {
            DEMO_FB_REPO.into()
        },
        sources: sources.iter().map(|s| s.to_string()).collect(),
        schedule: schedule.unwrap_or("manual").into(),
        schedule_on: schedule.is_some(),
        last_run: last.map(|l| l.0.to_owned()),
        last_result: last.map(|l| l.1.to_owned()),
        next_run: schedule.map(|_| "2026-12-24 00:00".into()),
        health,
        message: message.into(),
        files: if last.is_some() { 1_843 } else { 0 },
        bytes: if last.is_some() { 2_104_211_456 } else { 0 },
        schedule_installed: schedule.is_some(),
        keep: (name == "photos").then(|| fb::Policy {
            daily: 7,
            weekly: 4,
            monthly: 12,
            ..fb::Policy::default()
        }),
        exclude: if name == "photos" {
            vec!["*.tmp".into(), ".thumbnails/".into()]
        } else {
            Vec::new()
        },
    }
}

/// A made-up folder of a snapshot: two backed-up folders at the top, a few
/// years of pictures; the incomplete snapshot has two damaged files.
pub fn demo_fb_ls(snapshot: &str, path: &str) -> Result<Vec<fb::SnapEntry>, String> {
    let damaged = snapshot.starts_with(&format!("{:08x}", 0x3fa2_19c0u32 + 7919));
    let dir = |p: &str| fb::SnapEntry {
        path: p.into(),
        name: p.rsplit('/').next().unwrap_or(p).into(),
        dir: true,
        kind: "dir",
        size: 0,
        mtime: "2026-12-20T09:14:02Z".into(),
        unreadable_bytes: 0,
        error: None,
    };
    let file = |p: &str, size: u64, bad: u64| fb::SnapEntry {
        dir: false,
        kind: "file",
        size,
        unreadable_bytes: bad,
        ..dir(p)
    };
    let path = path.trim_matches('/');
    let v = match path {
        "" => vec![dir("Pictures"), dir("Family")],
        "Pictures" => vec![
            dir("Pictures/2024"),
            dir("Pictures/2025"),
            file("Pictures/cover.png", 412_330, 0),
        ],
        "Pictures/2024" => (1..=12)
            .map(|i| {
                file(
                    &format!("Pictures/2024/garden-{i:02}.jpg"),
                    2_400_000 + i * 1000,
                    0,
                )
            })
            .collect(),
        "Pictures/2025" => (1..=8)
            .map(|i| {
                let bad = match (damaged, i) {
                    (true, 4) => 262_144,
                    (true, 5) => 65_536,
                    _ => 0,
                };
                file(
                    &format!("Pictures/2025/beach-{i:02}.jpg"),
                    3_100_000 + i * 1000,
                    bad,
                )
            })
            .collect(),
        "Family" => vec![
            file("Family/birthday.mp4", 734_003_200, 0),
            file("Family/wedding.mp4", 1_203_334_144, 0),
        ],
        p => return Err(format!("{p}: not in the snapshot")),
    };
    Ok(v)
}

/// The made-up backup jobs, one in every health state.
pub fn demo_fb_jobs() -> Vec<fb::JobRow> {
    vec![
        demo_fb_job(
            "documents",
            "partial",
            "2 file(s) or folder(s) could not be read completely (first: /home/user/Documents/scan-07.pdf: Input/output error)",
            &["/home/user/Documents"],
            Some(("2026-12-22 18:00", "partial")),
            Some("Mon..Fri 18:00"),
        ),
        demo_fb_job(
            "music",
            "failed",
            "the repository /media/user/Backup2/repo is not there; is the backup disk connected and mounted?",
            &["/home/user/Music"],
            Some(("2026-12-21 09:12", "failed")),
            None,
        ),
        demo_fb_job(
            "new-camera",
            "never",
            "not run yet",
            &["/home/user/Pictures/Camera"],
            None,
            None,
        ),
        demo_fb_job(
            "old-laptop",
            "stopped",
            "the last backup was stopped before it finished",
            &["/home/user/Rescue/old-laptop"],
            Some(("2026-12-19 20:40", "stopped")),
            None,
        ),
        demo_fb_job(
            "photos",
            "ok",
            "last backup 2026-12-23 00:00",
            &["/home/user/Pictures", "/home/user/Videos/Family"],
            Some(("2026-12-23 00:04", "ok")),
            Some("daily"),
        ),
        demo_fb_job(
            "projects",
            "missed",
            "no successful backup since 2026-12-14 02:30 (schedule: weekly); is the backup disk connected?",
            &["/home/user/Projects"],
            Some(("2026-12-14 02:31", "ok")),
            Some("weekly"),
        ),
        demo_fb_job(
            "videos",
            "running",
            "a backup is running",
            &["/home/user/Videos"],
            Some(("2026-12-16 03:00", "ok")),
            Some("weekly"),
        ),
    ]
}

/// The made-up snapshots of a job, newest first; the repository of the
/// "music" job is not connected.
pub fn demo_fb_snapshots(
    repo: &Path,
    job: &str,
) -> Result<(Vec<fb::SnapshotRow>, Vec<String>), String> {
    if repo != Path::new(DEMO_FB_REPO) {
        return Err(format!(
            "The repository {} is not there; is the backup disk connected and mounted?",
            repo.display()
        ));
    }
    let days = ["23", "22", "21", "20", "19", "18", "15", "08", "01"];
    let rows = days
        .iter()
        .enumerate()
        .map(|(i, d)| fb::SnapshotRow {
            id: format!(
                "{:08x}{}",
                0x3fa2_19c0u32.wrapping_add(i as u32 * 7919),
                "0".repeat(56)
            ),
            short_id: format!("{:08x}", 0x3fa2_19c0u32.wrapping_add(i as u32 * 7919)),
            time_local: format!("2026-12-{d} 00:0{}", i % 6),
            job: Some(job.to_owned()),
            paths: vec!["/home/user/Pictures".into()],
            complete: i != 1,
            errors_total: if i == 1 { 2 } else { 0 },
            files: 1_843 - i as u64 * 11,
            bytes: 2_104_211_456 - i as u64 * 31_000_000,
            bytes_new: 34_000_000 + i as u64 * 1_200_000,
        })
        .collect();
    Ok((rows, Vec::new()))
}

/// Progress steps of a made-up job; false when stopped.
fn demo_fb_steps(
    b: &DemoBackend,
    until: f64,
    stop: &AtomicBool,
    ev: &mut dyn FnMut(JobEvent),
    line: impl Fn(f64) -> String,
) -> bool {
    for i in 0..=20 {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let f = (f64::from(i) / 20.0).min(until);
        ev(JobEvent::Fraction(Some(f), line(f)));
        std::thread::sleep(b.delay / 4);
    }
    true
}

/// A made-up run of `job`: "documents" leaves two files unread, "music"
/// cannot find its disk, the rest are saved.
pub fn demo_fb_ran(job: &str, finished: bool) -> fb::Ran {
    let mut r = fb::Ran {
        job: job.into(),
        result: "ok".into(),
        verdict: format!("Backup '{job}' saved: 1843 files, 32.4 MiB new"),
        snapshot: Some("3fa219c0".into()),
        files: 1_843,
        bytes: 2_104_211_456,
        bytes_new: 34_000_000,
        unread: Vec::new(),
        unread_total: 0,
    };
    if !finished {
        r.result = "stopped".into();
        r.verdict = format!("Backup '{job}' stopped");
        r.snapshot = None;
    } else if job == "music" {
        r.result = "failed".into();
        r.verdict = "Backup 'music' failed: the repository /media/user/Backup2/repo is not there; is the backup disk connected and mounted?".into();
        r.snapshot = None;
    } else if job == "documents" {
        r.result = "partial".into();
        r.verdict = "Backup 'documents' saved, but 2 file(s) could not be read completely".into();
        r.unread = vec![
            "/home/user/Documents/scan-07.pdf: Input/output error (os error 5)".into(),
            "/home/user/Documents/old/thesis-draft.odt: Input/output error (os error 5)".into(),
        ];
        r.unread_total = 2;
    }
    r
}

/// A made-up restore: the incomplete snapshot gives back two files with
/// lost parts.
pub fn demo_fb_restored(
    _repo: &Path,
    snapshot: &str,
    paths: &[String],
    target: &Path,
) -> fb::Restored {
    if let Some(p) = paths.first() {
        // One item: what the browser listed for it.
        let (files, bytes) = demo_fb_ls(snapshot, &crate::fbackup::parent_path(p))
            .ok()
            .and_then(|v| v.into_iter().find(|e| &e.path == p))
            .map(|e| {
                if e.dir {
                    let inner = demo_fb_ls(snapshot, p).unwrap_or_default();
                    (inner.len() as u64, inner.iter().map(|e| e.size).sum())
                } else {
                    (1, e.size)
                }
            })
            .unwrap_or((0, 0));
        return fb::Restored {
            target: target.to_owned(),
            files,
            dirs: 1,
            bytes,
            files_intact: files,
            ..fb::Restored::default()
        };
    }
    let mut r = fb::Restored {
        target: target.to_owned(),
        files: 1_843,
        dirs: 212,
        bytes: 2_104_211_456,
        files_intact: 1_843,
        ..fb::Restored::default()
    };
    if snapshot.starts_with(&format!("{:08x}", 0x3fa2_19c0u32 + 7919)) {
        r.files_intact = 1_841;
        r.damaged = vec![
            (
                "Pictures/2025/beach-04.jpg".into(),
                "could not be read when it was backed up".into(),
                262_144,
            ),
            (
                "Pictures/2025/beach-05.jpg".into(),
                "could not be read when it was backed up".into(),
                65_536,
            ),
        ];
    }
    r
}

/// A made-up check: one damaged pack, repaired when asked.
pub fn demo_fb_verified(full: bool, repair: bool) -> fb::Verified {
    fb::Verified {
        ok: repair,
        full,
        repair,
        snapshots: 9,
        packs: 412,
        blobs: 25_118,
        bytes_read: if full { 6_442_450_944 } else { 0 },
        problems: vec![(
            "pack".into(),
            "7c41e2d0".into(),
            "checksum mismatch at offset 9437184".into(),
            repair,
        )],
        affected: if repair {
            Vec::new()
        } else {
            vec![
                ("3fa219c0".into(), "Pictures/2024/wedding-112.jpg".into()),
                ("3fa219c0".into(), "Pictures/2024/wedding-113.jpg".into()),
            ]
        },
        affected_total: if repair { 0 } else { 2 },
        repaired_packs: u64::from(repair),
        index_rebuilt: false,
        parity_created: 0,
    }
}

/// A made-up prune: the newest `last + daily + weekly` snapshots are kept.
pub fn demo_fb_pruned(repo: &Path, job: &str, policy: fb::Policy, dry_run: bool) -> fb::Pruned {
    let snaps = demo_fb_snapshots(repo, job)
        .map(|s| s.0)
        .unwrap_or_default();
    // Made up: the newest `last`, one a day for up to five days, the
    // oldest of the month for `monthly`.
    let last = policy.last as usize;
    let days = last + (policy.daily as usize).min(5);
    let decisions: Vec<fb::Decision> = snaps
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let why = if i < last {
                Some("last")
            } else if i < days {
                Some("daily")
            } else if i == 7 && policy.monthly > 0 {
                Some("monthly")
            } else {
                None
            };
            fb::Decision {
                short_id: s.short_id.clone(),
                time_local: s.time_local.clone(),
                keep: why.is_some(),
                reasons: why.into_iter().map(String::from).collect(),
            }
        })
        .collect();
    let kept = decisions.iter().filter(|d| d.keep).count() as u64;
    fb::Pruned {
        dry_run,
        removed: decisions.len() as u64 - kept,
        kept,
        bytes_freed: (decisions.len() as u64 - kept) * 34_000_000,
        decisions,
        warnings: Vec::new(),
    }
}

// ==== fbackup helpers (end) ====
