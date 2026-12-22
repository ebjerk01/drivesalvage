// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs the app's backup job without the window, for testing the job runner on
//! real hardware: `backup DEVICE FOLDER LABEL`. Same steps, folder layout and
//! work log as the Start backup button; read-only, never ejects.
//!
//! Provenance: original code over the app library.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use drivesalvage_appcore::{make_job, Job, Update};

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [dev, folder, label] = a.as_slice() else {
        return Err("usage: backup DEVICE FOLDER LABEL".into());
    };
    let job_dir = make_job(Path::new(folder), label)?;
    let mut d = drivesalvage::optical::open_device(Path::new(dev), 30)?;
    let max = d.max_transfer_bytes();
    let job = Job {
        project: job_dir.join("disc.dsr"),
        label: label.clone(),
        device: dev.into(),
        extract: true,
        read: true,
        settings: Default::default(),
    };
    let r = job.run(Some((&mut d, max)), &AtomicBool::new(false), &mut |u| {
        if let Update::Step(s) = u {
            eprintln!("step: {s}");
        }
    })?;
    println!(
        "{}\nclean={} failed={}\n{}",
        r.verdict,
        r.clean,
        r.failed,
        r.folder.display()
    );
    Ok(())
}
