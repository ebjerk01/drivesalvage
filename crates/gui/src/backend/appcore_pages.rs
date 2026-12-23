// SPDX-License-Identifier: GPL-3.0-or-later
//! The pages' backend over appcore (the real one). Drives are limited by
//! the same vendor/device filter as Disc backup: a device outside it is
//! never opened.
//!
//! Provenance: original code over appcore's public API.
#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::atomic::AtomicBool;

use drivesalvage::archive::BatchEvent;
use drivesalvage_appcore::audio::{self, Disc, RipOptions, Ripped};
use drivesalvage_appcore::audio_names::{self, Found};
use drivesalvage_appcore::devices;
use drivesalvage_appcore::disks;
use drivesalvage_appcore::library::{self, BatchOptions, ReportView};
use drivesalvage_appcore::library_check::{self, Choice};
use drivesalvage_appcore::library_view;
use drivesalvage_appcore::service_client::{self, Status};
use drivesalvage_appcore::worklog::{self, JobEntry, LogLine};
use drivesalvage_appcore::Update;

use crate::library::LibraryData;

use super::appcore::AppcoreBackend;
use super::pages::{read_index, read_worklog, Pages};
use super::sysfs;
use super::DriveInfo;
use crate::drives::{Details, Device, Kind};

impl AppcoreBackend {
    /// Whether the filter lets the app use this device.
    fn page_allows(&self, d: &Device) -> bool {
        self.filter.allows(&DriveInfo {
            device: d.node.clone(),
            vendor: d.vendor.clone(),
            model: d.model.clone(),
        })
    }
}

fn block_name(node: &Path) -> String {
    node.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl Pages for AppcoreBackend {
    fn job_index(&self) -> Result<Vec<JobEntry>, String> {
        read_index(&worklog::index_path())
    }

    fn job_log(&self, folder: &Path) -> Result<Vec<LogLine>, String> {
        read_worklog(folder)
    }

    fn devices(&self) -> Vec<Device> {
        let mut v: Vec<Device> = sysfs::optical_drives(&self.sys, &self.filter)
            .into_iter()
            .map(|d| Device {
                kind: Kind::Optical,
                node: d.device,
                vendor: d.vendor,
                model: d.model,
                bus: String::new(),
                size: None,
                rotational: false,
                removable: true,
                system: false,
            })
            .collect();
        v.extend(
            disks::list()
                .into_iter()
                .map(|k| Device {
                    kind: Kind::Disk,
                    node: k.node,
                    vendor: k.vendor,
                    model: k.model,
                    bus: k.bus.name().to_owned(),
                    size: Some(k.size),
                    rotational: k.rotational,
                    removable: k.removable,
                    system: k.system,
                })
                .filter(|d| self.page_allows(d)),
        );
        v
    }

    fn device_details(&self, d: &Device) -> Result<Details, String> {
        // Only a device the list (and its filter) offers is ever opened.
        if !self.devices().iter().any(|x| x.node == d.node) {
            return Err(format!(
                "{} is not one of the drives this app may use",
                d.node.display()
            ));
        }
        let name = block_name(&d.node);
        let mut x = Details {
            transport: devices::transport_path(&self.sys, &name),
            ..Details::default()
        };
        match d.kind {
            Kind::Optical => {
                let o = devices::optical_identify(&d.node)?;
                x.identity = vec![
                    ("Vendor".into(), o.vendor.clone()),
                    ("Model".into(), o.product.clone()),
                    ("Firmware".into(), o.revision.clone()),
                    (
                        "Firmware date".into(),
                        o.firmware_date.clone().unwrap_or_else(|| "–".into()),
                    ),
                    (
                        "Interface".into(),
                        o.interface.clone().unwrap_or_else(|| "–".into()),
                    ),
                    ("Medium".into(), o.medium.clone()),
                ];
                if let Some(s) = &o.serial {
                    x.identity.push(("Serial".into(), s.clone()));
                }
                x.capabilities = o.capabilities;
                x.profiles = o.profiles;
                x.writes = o.writes;
                x.errors = o.errors;
                match devices::db_match(&o.vendor, &o.product) {
                    Some(m) => x.db = devices::db_lines(&m),
                    None => {
                        x.db_note = "This drive is not in the drive database: rip audio with a read offset you measured (or a disc in AccurateRip).".into()
                    }
                }
                x.firmware = drivesalvage_appcore::diagnose::firmware_text(&d.node);
            }
            Kind::Disk => {
                x.identity = vec![
                    ("Vendor".into(), d.vendor.clone()),
                    ("Model".into(), d.model.clone()),
                    (
                        "Firmware".into(),
                        devices::firmware_revision(&self.sys, &name).unwrap_or_else(|| "–".into()),
                    ),
                    ("Bus".into(), d.bus.clone()),
                    (
                        "Size".into(),
                        d.size.map(crate::human::bytes).unwrap_or_default(),
                    ),
                    (
                        "Kind".into(),
                        format!(
                            "{}{}",
                            d.kind_word(),
                            if d.system { ", the running system" } else { "" }
                        ),
                    ),
                ];
                let (h, _) = disks::smart(&d.node);
                x.health = Some((h.level, h.text));
                x.db_note = "The drive database lists optical drives; disks are judged by their SMART data.".into();
                x.firmware = drivesalvage_appcore::diagnose::firmware_text(&d.node);
            }
        }
        Ok(x)
    }

    fn audio_info(&self, device: &Path) -> Result<Disc, String> {
        self.optical_allowed(device)?;
        audio::info(device)
    }

    fn audio_names(&self, device: &Path, release: Option<&str>) -> Result<Found, String> {
        self.optical_allowed(device)?;
        match release {
            Some(r) => audio_names::lookup_release(device, r),
            None => audio_names::lookup(device),
        }
    }

    fn audio_rip(
        &self,
        o: &RipOptions,
        disc: &Disc,
        stop: &AtomicBool,
        update: &mut dyn FnMut(Update),
    ) -> Result<Ripped, String> {
        self.optical_allowed(&o.device)?;
        audio::rip(o, disc, stop, update)
    }

    fn audio_verify(&self, report: &Path, accuraterip: bool) -> Result<(bool, String), String> {
        audio::verify(report, accuraterip)
    }

    fn library_open(&self, root: &Path) -> Result<LibraryData, String> {
        let entries = library::load(root)?;
        let reports = library::batches(root)?
            .iter()
            .map(|r| {
                let (t, s) = library::report_line(r);
                (r.id.clone(), t, s)
            })
            .collect();
        let fresh = entries.is_empty();
        Ok(LibraryData {
            checks: if fresh {
                Default::default()
            } else {
                library_view::last_checks(root)?
            },
            presets: library::presets(root).unwrap_or_default(),
            unfinished: if fresh {
                None
            } else {
                library_check::unfinished(root)
            },
            entries,
            reports,
        })
    }

    fn library_report(&self, root: &Path, id: &str) -> Result<ReportView, String> {
        library::report(root, id).map(|r| library::report_view(&r))
    }

    fn library_batch(
        &self,
        o: &BatchOptions,
        stop: &AtomicBool,
        map: &mut dyn FnMut(super::pages_b::JobEvent),
        events: &mut dyn FnMut(Option<usize>, &BatchEvent),
    ) -> Result<String, String> {
        for d in &o.drives {
            self.optical_allowed(d)?;
        }
        let (o, s) = self.batch_settings(o)?;
        let mut feed = super::appcore_pages_b::feed(map);
        let mut update = |u: Update| {
            if matches!(u, Update::MapReset(_) | Update::Map(_)) {
                feed(u)
            }
        };
        library::batch(&o, &s, stop, &mut update, events).map(|r| r.ended)
    }

    fn library_save_preset(
        &self,
        o: &BatchOptions,
        name: &str,
        replace: bool,
    ) -> Result<String, String> {
        let s = self
            .settings
            .as_deref()
            .map(drivesalvage_appcore::Settings::load)
            .unwrap_or_default();
        library::save_preset(o, &s, name, "", replace).map(|p| p.name)
    }

    fn library_delete_preset(&self, root: &Path, name: &str) -> Result<String, String> {
        library::delete_preset(root, name).map(|p| p.name)
    }

    fn library_save_note(
        &self,
        root: &Path,
        id: &str,
        title: &str,
        notes: &str,
    ) -> Result<drivesalvage_archive::Entry, String> {
        library::save_note(root, id, title, notes)
    }

    fn library_export(&self, root: &Path, dir: &Path) -> Result<String, String> {
        let n = library::export_html(root, dir, false)?;
        Ok(format!(
            "Catalogue page written: {} in {}",
            crate::human::plural(n as u64, "disc", "discs"),
            dir.display()
        ))
    }

    fn library_rebuild(&self, root: &Path, stop: &AtomicBool) -> Result<String, String> {
        let r = library::rebuild(root, stop)?;
        Ok(rebuilt_line(r.discs, r.files, r.removed_entries.len()))
    }

    fn service_start(&self, o: &BatchOptions) -> Result<String, String> {
        for d in &o.drives {
            self.optical_allowed(d)?;
        }
        let (o, s) = self.batch_settings(o)?;
        let a = library::run_args(&o, &s);
        let job = format!("app-{}", jiff::Timestamp::now().as_millisecond());
        service_client::start(&a, &job)?;
        Ok("Batch started in the background service: it goes on when the app is closed".into())
    }

    fn service_control(&self, c: &crate::library::ServiceCtl) -> Result<String, String> {
        use crate::library::ServiceCtl;
        match c {
            ServiceCtl::Intake(paused) => service_client::set_intake(*paused).map(|_| {
                if *paused {
                    "Intake paused: the service takes no new disc".into()
                } else {
                    "Intake resumed".into()
                }
            }),
            ServiceCtl::StopBatch(job) => service_client::stop(Some(job))
                .map(|_| "The service's batch stops after its current step".into()),
            ServiceCtl::StopDrive(d) => {
                self.optical_allowed(d)?;
                service_client::stop_drive(d)
                    .map(|_| format!("{} stops after its current step", d.display()))
            }
            ServiceCtl::Eject(d) => {
                self.optical_allowed(d)?;
                service_client::eject(d).map(|_| format!("{} ejected", d.display()))
            }
        }
    }

    fn library_check(
        &self,
        root: &Path,
        choice: Choice,
        stop: &AtomicBool,
        update: &mut dyn FnMut(Update),
    ) -> Result<(bool, String, String), String> {
        library_check::run(root, choice, stop, update).map(|r| {
            (
                r.ok(),
                library_check::verdict(&r),
                library_check::details(&r),
            )
        })
    }

    fn service_status(&self) -> Option<Result<Status, String>> {
        service_client::running().then(service_client::status)
    }

    fn library_thumb(&self, root: &Path, image: &str) -> Result<Vec<u8>, String> {
        use std::io::Read;
        let p = crate::library_x::thumb_path(root, image)
            .ok_or_else(|| format!("not a thumbnail name: {image}"))?;
        // Thumbnails are small (160 px); never read more than 4 MB.
        let mut v = Vec::new();
        std::fs::File::open(&p)
            .and_then(|f| f.take(4 << 20).read_to_end(&mut v))
            .map_err(|e| format!("{}: {e}", p.display()))?;
        Ok(v)
    }

    fn library_check_timer(&self, root: &Path) -> bool {
        service_client::library_check_on(root)
    }

    fn set_library_check_timer(&self, root: &Path, on: bool) -> Result<(), String> {
        service_client::set_library_check(root, on)
    }

    fn salvage_preview(&self, path: &Path) -> Result<Vec<u8>, String> {
        use std::io::Read;
        // Previews are small (240 px); never read more than 8 MB.
        let mut v = Vec::new();
        std::fs::File::open(path)
            .and_then(|f| f.take(8 << 20).read_to_end(&mut v))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(v)
    }
}

/// What a rebuild did, in words.
pub fn rebuilt_line(discs: usize, files: u64, removed: usize) -> String {
    let mut s = format!(
        "Catalogue rebuilt: {}, {}",
        crate::human::plural(discs as u64, "disc", "discs"),
        crate::human::plural(files, "file", "files")
    );
    if removed > 0 {
        s.push_str(&format!(
            "; {} of discs whose folder is gone removed",
            crate::human::plural(removed as u64, "entry", "entries")
        ));
    }
    s
}

impl AppcoreBackend {
    /// The app's settings for a batch, with its preset applied.
    fn batch_settings(
        &self,
        o: &BatchOptions,
    ) -> Result<(BatchOptions, drivesalvage_appcore::Settings), String> {
        let mut s = self
            .settings
            .as_deref()
            .map(drivesalvage_appcore::Settings::load)
            .unwrap_or_default();
        let mut o = o.clone();
        if let Some(name) = o.preset.clone() {
            let presets = library::presets(&o.library)?;
            let p = presets
                .iter()
                .find(|p| p.name == name)
                .ok_or_else(|| format!("The preset “{name}” is no longer in the library"))?;
            library::apply_preset(p, &mut s, &mut o)?;
        }
        Ok((o, s))
    }

    /// Only an optical drive the list (and its filter) offers is opened.
    fn optical_allowed(&self, device: &Path) -> Result<(), String> {
        if sysfs::optical_drives(&self.sys, &self.filter)
            .iter()
            .any(|d| d.device == device)
        {
            Ok(())
        } else {
            Err(format!(
                "{} is not one of the optical drives this app may use",
                device.display()
            ))
        }
    }
}
