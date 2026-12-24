// SPDX-License-Identifier: GPL-3.0-or-later
//! The "Data tapes & archives" page over appcore (`datatape`, `archives`).
//! A tape drive is used only when the list (and the app's drive filter)
//! offers it.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage_appcore::archives::{self, ExtractRequest, Extracted, Opened, Source, What};
use drivesalvage_appcore::datatape::{
    self, Drive, DriveView, Motion, ReadOptions, ReadOutcome, TapeEvent,
};

use super::appcore::AppcoreBackend;
use super::appcore_pages_b::feed;
use super::pages_d::{JobEvent, PagesD};
use super::DriveInfo;

impl AppcoreBackend {
    /// `node` is one of the drives the list offers (the node or its sg).
    fn tape_allowed(&self, node: &Path) -> Result<(), String> {
        if self
            .dt_drives()
            .iter()
            .any(|d| d.node == node || d.sg.as_deref() == Some(node))
        {
            Ok(())
        } else {
            Err(format!(
                "{} is not one of the tape drives this app may use",
                node.display()
            ))
        }
    }
}

impl PagesD for AppcoreBackend {
    fn dt_drives(&self) -> Vec<Drive> {
        // `sys` is the sysfs mount (`/sys`); the list reads below its parent.
        datatape::list_in(self.sys.parent().unwrap_or(Path::new("/")))
            .into_iter()
            .filter(|d| {
                self.filter.allows(&DriveInfo {
                    device: d.node.clone(),
                    vendor: d.vendor.clone(),
                    model: d.model.clone(),
                })
            })
            .collect()
    }

    fn dt_identify(&self, node: &Path) -> Result<DriveView, String> {
        self.tape_allowed(node)?;
        datatape::identify(node)
    }

    fn dt_motion(&self, node: &Path, m: Motion, allowed: bool) -> Result<String, String> {
        if !allowed {
            return datatape::motion(node, m, false);
        }
        self.tape_allowed(node)?;
        datatape::motion(node, m, allowed)
    }

    fn dt_read(
        &self,
        node: &Path,
        o: &ReadOptions,
        stop: &Arc<AtomicBool>,
        ev: &mut dyn FnMut(TapeEvent),
    ) -> Result<ReadOutcome, String> {
        self.tape_allowed(node)?;
        datatape::read(node, o, stop, ev)
    }

    fn dt_parent(&self) -> PathBuf {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
    }

    fn dt_exists(&self, p: &Path) -> bool {
        p.exists()
    }

    fn arch_what(&self, p: &Path) -> What {
        archives::what(p)
    }

    fn arch_open(
        &self,
        src: &Source,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Opened, String> {
        let mut last = std::time::Instant::now();
        archives::open(src, &|| stop.load(Ordering::Relaxed), &mut |p| {
            if last.elapsed().as_millis() >= 100 {
                last = std::time::Instant::now();
                ev(JobEvent::Fraction(
                    (p.total > 0).then_some(p.done as f64 / p.total as f64),
                    format!("{} members so far", p.members),
                ));
            }
        })
    }

    fn arch_extract(
        &self,
        req: &ExtractRequest,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Extracted, String> {
        let mut up = feed(ev);
        archives::extract(req, stop, &mut up)
    }
}
