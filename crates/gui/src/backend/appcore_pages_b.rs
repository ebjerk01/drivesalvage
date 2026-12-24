// SPDX-License-Identifier: GPL-3.0-or-later
//! The wave-B pages' backend over appcore (the real one). Disks are limited
//! by the same vendor/device filter as the other pages: a block device
//! outside it is never opened, read or diagnosed.
//!
//! Provenance: original code over appcore's public API.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use drivesalvage_appcore::diagnose::{self, View as Diagnosis};
use drivesalvage_appcore::diskfiles::{Copied, Pick, Scanned};
use drivesalvage_appcore::disks::{self, Disk, Level};
use drivesalvage_appcore::images::{self, Opened};
use drivesalvage_appcore::rescue::{self, Outcome, Preflight};
use drivesalvage_appcore::salvage::{self, Salvaged};
use drivesalvage_appcore::sources::{self, Detected, PoolView, Source};
use drivesalvage_appcore::Update;

use super::appcore::{convert_map, AppcoreBackend};
use super::pages::Pages;
use super::pages_b::{JobEvent, PagesB};
use super::DriveInfo;
use crate::images::{ImageDone, ImageJob};
use crate::map::Cell;

fn is_block(p: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(p).is_ok_and(|m| m.file_type().is_block_device())
}

/// Files, Images and Salvage read images only: a disk is rescued first.
fn image_only(p: &Path) -> Result<(), String> {
    if is_block(p) {
        Err(format!(
            "{} is a device: rescue it into an image on the Disk rescue page first, then open the image",
            p.display()
        ))
    } else {
        Ok(())
    }
}

fn source_images(src: &Source) -> Result<(), String> {
    match src {
        Source::Image { image, .. } | Source::Android { image, .. } => image_only(image),
        Source::Zfs(t) => t.members.iter().try_for_each(|m| image_only(m)),
    }
}

fn cell(c: drivesalvage_appcore::sectormap::Cell) -> Cell {
    use drivesalvage_appcore::sectormap::Cell as A;
    match c {
        A::Good => Cell::Good,
        A::Recovered => Cell::Recovered,
        A::Untried => Cell::Untried,
        A::Pending => Cell::Pending,
        A::Bad => Cell::Bad,
        A::Gap => Cell::Gap,
    }
}

/// appcore's updates as page events.
pub fn job_event(u: Update) -> Option<JobEvent> {
    Some(match u {
        Update::Step(s) => JobEvent::Step(s),
        Update::Fraction(f, s) => JobEvent::Fraction(f, s),
        Update::MapReset(m) => JobEvent::MapReset(convert_map(&m)),
        Update::Map(d) => JobEvent::Map(
            d.into_iter()
                .map(|d| (d.start..d.end, cell(d.cell)))
                .collect(),
        ),
        Update::Progress { done, total, .. } => JobEvent::Fraction(
            (total > 0).then_some(done as f64 / total as f64),
            String::new(),
        ),
        Update::Audio(_) => return None,
    })
}

pub(crate) fn feed(ev: &mut dyn FnMut(JobEvent)) -> impl FnMut(Update) + '_ {
    move |u| {
        if let Some(e) = job_event(u) {
            ev(e)
        }
    }
}

impl AppcoreBackend {
    fn disk_allowed(&self, d: &Disk) -> bool {
        self.filter.allows(&DriveInfo {
            device: d.node.clone(),
            vendor: d.vendor.clone(),
            model: d.model.clone(),
        })
    }

    /// A block device may be read only when the list (and its filter)
    /// offers it; files are always fine.
    fn source_allowed(&self, p: &Path) -> Result<(), String> {
        if !is_block(p) || self.rescue_disks().iter().any(|d| d.node == p) {
            Ok(())
        } else {
            Err(format!(
                "{} is not one of the disks this app may use",
                p.display()
            ))
        }
    }
}

impl PagesB for AppcoreBackend {
    fn rescue_disks(&self) -> Vec<Disk> {
        disks::list()
            .into_iter()
            .filter(|d| self.disk_allowed(d))
            .collect()
    }

    fn disk_health(&self, node: &Path) -> Result<(Level, String), String> {
        self.source_allowed(node)?;
        if !is_block(node) {
            return Err(format!("{} is not a disk", node.display()));
        }
        let (h, _) = disks::smart(node);
        Ok((h.level, h.text))
    }

    fn rescue_map_in(&self, folder: &Path) -> Result<String, String> {
        let rd = std::fs::read_dir(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let mut maps: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "map") && p.is_file())
            .collect();
        maps.sort();
        maps.first()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .ok_or_else(|| "No rescue map (.map) in that folder".into())
    }

    fn rescue_preflight(&self, o: &rescue::Options) -> Result<Preflight, String> {
        self.source_allowed(&o.source)?;
        rescue::preflight(o)
    }

    fn rescue_run(
        &self,
        o: &rescue::Options,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Outcome, String> {
        self.source_allowed(&o.source)?;
        rescue::run(o, stop, &mut feed(ev))
    }

    fn files_detect(&self, p: &Path) -> (Detected, Option<PathBuf>) {
        let d = sources::detect(p);
        let map = match d {
            Detected::Raw | Detected::Android(_) => sources::map_for(p),
            _ => None,
        };
        (d, map)
    }

    fn files_pool(&self, members: &[PathBuf], txg: Option<u64>) -> Result<PoolView, String> {
        members.iter().try_for_each(|m| image_only(m))?;
        sources::zfs_pool(members, txg)
    }

    fn files_scan(
        &self,
        src: &Source,
        search: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Scanned, String> {
        source_images(src)?;
        sources::scan(src, search, stop, &mut feed(ev))
    }

    fn files_copy(
        &self,
        src: &Source,
        scanned: &Scanned,
        picks: &[Pick],
        deleted: bool,
        out: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Copied, String> {
        source_images(src)?;
        sources::copy(src, scanned, picks, deleted, out, stop, &mut feed(ev))
    }

    fn files_copy_volume(
        &self,
        t: &sources::ZfsTarget,
        out: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<sources::VolumeCopied, String> {
        t.members.iter().try_for_each(|m| image_only(m))?;
        sources::zfs_copy_volume(t, out, stop, &mut feed(ev))
    }

    fn files_preview(
        &self,
        src: &Source,
        scanned: &Scanned,
        node: usize,
    ) -> Result<Vec<u8>, String> {
        source_images(src)?;
        sources::photo_preview(src, scanned, node, sources::PREVIEW_SIDE)
    }

    fn image_open(&self, p: &Path) -> Result<Opened, String> {
        image_only(p)?;
        images::open(p)
    }

    fn image_job(
        &self,
        job: &ImageJob,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<ImageDone, String> {
        match job {
            ImageJob::Extract { image, .. } | ImageJob::Dat { image, .. } => image_only(image)?,
            ImageJob::Convert { input, .. } => image_only(input)?,
            ImageJob::Verify(p) | ImageJob::Hashes(p) => image_only(p)?,
            ImageJob::Redumper { dump, .. } => image_only(dump)?,
        }
        let mut up = feed(ev);
        let report = |r: images::Report, output: Option<PathBuf>| ImageDone {
            ok: r.ok,
            verdict: r.verdict,
            text: r.text,
            extracted: None,
            output,
        };
        match job {
            ImageJob::Extract {
                image,
                map,
                out,
                include_damaged,
                view,
            } => images::extract(
                image,
                map.as_deref(),
                view.map_or_else(images::View::default, |(session_start, raw_first_lba)| {
                    images::View {
                        session_start,
                        raw_first_lba,
                    }
                }),
                out,
                *include_damaged,
                stop,
                &mut up,
            )
            .map(|x| ImageDone {
                ok: x.damaged == 0 && x.errors.is_empty(),
                verdict: x.verdict(),
                text: x.errors.join("\n"),
                extracted: Some(x.dest.clone()),
                output: None,
            }),
            ImageJob::Convert {
                input,
                output,
                repair,
            } => images::convert(input, output, *repair, stop, &mut up)
                .map(|r| report(r, Some(output.clone()))),
            ImageJob::Verify(p) => images::verify(p, stop, &mut up).map(|r| report(r, None)),
            ImageJob::Hashes(p) => images::hashes(p, stop, &mut up).map(|r| report(r, None)),
            ImageJob::Dat { image, dat } => {
                images::verify_dat(image, dat, stop, &mut up).map(|r| report(r, None))
            }
            ImageJob::Redumper { dump, out } => images::redumper_import(dump, out, stop, &mut up)
                .map(|r| report(r, Some(out.clone()))),
        }
    }

    fn photorec(&self) -> bool {
        salvage::photorec_installed()
    }

    fn salvage_run(
        &self,
        o: &salvage::Options,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Salvaged, String> {
        image_only(&o.image)?;
        salvage::run(o, stop, &mut feed(ev))
    }

    fn diagnose(&self, device: &Path) -> Result<Diagnosis, String> {
        // Only a device the list (and its filter) offers is asked.
        if !self.devices().iter().any(|d| d.node == device) {
            return Err(format!(
                "{} is not one of the drives this app may use",
                device.display()
            ));
        }
        diagnose::device(device)
    }

    fn diagnose_files(&self, paths: &[PathBuf]) -> Result<Diagnosis, String> {
        diagnose::files(paths)
    }
}
