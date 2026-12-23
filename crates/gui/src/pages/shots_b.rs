// SPDX-License-Identifier: GPL-3.0-or-later
//! Screenshot states of the wave-B pages (Disk rescue, Files, Images,
//! Salvage, Diagnose; `--screenshot`), filled synchronously with the demo
//! data: nothing is opened, read or written.
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use std::path::PathBuf;

use drivesalvage_appcore::diskfiles::Copied;
use drivesalvage_appcore::sources::Detected;
use slint::ComponentHandle;

use crate::app::App;
use crate::backend::demo_pages::demo_devices;
use crate::backend::demo_pages_b::{
    demo_diagnosis, demo_disks, demo_health, demo_image, demo_image_done, demo_opened, demo_pool,
    demo_preflight, demo_rescue_events, demo_rescue_outcome, demo_salvage_out, demo_salvaged,
    demo_scan, DEMO_IMAGES, DEMO_RESCUE,
};
use crate::backend::pages_b::JobEvent;
use crate::files::Mode;
use crate::rescue::Flag;
use crate::ui::{AppState, AppWindow, DiagnoseState, ImagesState, RescueState};

const T: &str = "10:15:02";

fn page(app: &App, ui: &AppWindow, id: &str) {
    crate::shots::idle(app, ui);
    ui.global::<AppState>().set_page(id.into());
}

// ---- Disk rescue -------------------------------------------------------

/// The failing USB disk chosen, its SMART read, the folder set and checked.
fn rescue_setup(app: &App, folder: &str) {
    let mut st = app.pages.rescue.state.borrow_mut();
    st.today = "2026-12-22".into();
    st.set_disks(demo_disks());
    if let Some(n) = st.select(0) {
        let h = demo_health(&n);
        st.set_health(&n, h);
    }
    st.health_busy = None;
    st.set_folder(folder.into());
    st.set_flag(Flag::AllowDevice, true);
    st.set_retries(2);
    if let Some((g, o)) = st.check() {
        st.set_preflight(g, Ok(demo_preflight(&o)));
    }
}

fn rescue_run(app: &App, until: f64) {
    let mut st = app.pages.rescue.state.borrow_mut();
    if st.start().is_none() {
        return;
    }
    demo_rescue_events(until, &mut |e| {
        st.event(T, e);
        true
    });
}

pub fn rescue_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "rescue");
    rescue_setup(app, DEMO_RESCUE);
    super::rescue::render(app);
}

pub fn rescue_working(app: &App, ui: &AppWindow) {
    page(app, ui, "rescue");
    rescue_setup(app, DEMO_RESCUE);
    rescue_run(app, 0.55);
    super::rescue::render(app);
}

pub fn rescue_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "rescue");
    rescue_setup(app, DEMO_RESCUE);
    rescue_run(app, 1.6);
    {
        let mut st = app.pages.rescue.state.borrow_mut();
        let o = st.options();
        if let Some(o) = o {
            st.finish(Ok(demo_rescue_outcome(&o, false)), 1834.0);
        }
    }
    super::rescue::render(app);
}

pub fn rescue_summary(app: &App, ui: &AppWindow) {
    rescue_problems(app, ui);
    ui.global::<RescueState>().set_tab(2);
}

pub fn rescue_error(app: &App, ui: &AppWindow) {
    page(app, ui, "rescue");
    rescue_setup(app, "/media/failing");
    super::rescue::render(app);
}

// ---- Files -------------------------------------------------------------

fn files_image(app: &App) {
    let img = PathBuf::from(DEMO_RESCUE).join("failing-usb-2026-12-22/failing-usb.img");
    let mut st = app.pages.files.state.borrow_mut();
    st.set_image(img.clone());
    st.set_detected(&img, Detected::Raw, Some(img.with_extension("map")));
}

fn files_scan(app: &App, fraction: Option<f64>) {
    let mut st = app.pages.files.state.borrow_mut();
    let Some((src, _)) = st.scan() else {
        return;
    };
    match fraction {
        Some(f) => st.event(JobEvent::Fraction(
            Some(f),
            "Listing the files of partition 2 (NTFS)…".into(),
        )),
        None => {
            let s = demo_scan(&src);
            st.scanned(src, Ok(s));
        }
    }
}

pub fn files_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "files");
    files_image(app);
    super::files::render(app);
}

pub fn files_working(app: &App, ui: &AppWindow) {
    page(app, ui, "files");
    files_image(app);
    files_scan(app, Some(0.42));
    super::files::render(app);
}

pub fn files_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "files");
    files_image(app);
    files_scan(app, None);
    {
        let mut st = app.pages.files.state.borrow_mut();
        st.set_deleted(true);
        // The first damaged file of the second volume, opened.
        let rows = st.rows(0, st.len());
        if let Some(r) = rows
            .iter()
            .rev()
            .find(|r| r.has_children && !r.expanded && r.depth > 0)
        {
            st.toggle(r.index);
        }
        let rows = st.rows(0, st.len());
        if let Some(r) = rows
            .iter()
            .find(|r| r.tone == crate::backup::Tone::Warn || r.tone == crate::backup::Tone::Bad)
        {
            st.set_current(r.index);
        }
        let out = PathBuf::from(DEMO_RESCUE).join("failing-usb-files");
        if st.copy(true, out.clone()).is_some() {
            st.copy_done(Ok(Copied {
                out,
                files: 1_184,
                damaged: 3,
                deleted: 2,
                skipped: 0,
                errors: Vec::new(),
                cancelled: false,
                verdict: "1,184 files copied: 3 damaged (zeros where unreadable), 2 deleted".into(),
            }));
        }
    }
    super::files::render(app);
}

pub fn files_zfs(app: &App, ui: &AppWindow) {
    page(app, ui, "files");
    {
        let mut st = app.pages.files.state.borrow_mut();
        st.set_mode(Mode::Zfs);
        let members: Vec<PathBuf> = ["tank-disk1.img", "tank-disk2.img"]
            .iter()
            .map(|n| PathBuf::from(DEMO_IMAGES).join(n))
            .collect();
        st.add_members(members.clone());
        if st.read_pool().is_some() {
            st.set_pool(&members, Ok(demo_pool(None)));
        }
        st.set_dataset(2);
    }
    files_scan(app, None);
    super::files::render(app);
}

pub fn files_android(app: &App, ui: &AppWindow) {
    page(app, ui, "files");
    {
        let img = PathBuf::from(DEMO_IMAGES).join("super.img");
        let mut st = app.pages.files.state.borrow_mut();
        st.set_image(img.clone());
        st.set_detected(
            &img,
            Detected::Android("super (dynamic partitions)".into()),
            None,
        );
    }
    files_scan(app, None);
    super::files::render(app);
}

pub fn files_error(app: &App, ui: &AppWindow) {
    page(app, ui, "files");
    files_image(app);
    {
        let mut st = app.pages.files.state.borrow_mut();
        if let Some((src, _)) = st.scan() {
            st.scanned(
                src,
                Err(
                    "Cannot read the image: Input/output error (os error 5) at byte 1,048,576"
                        .into(),
                ),
            );
        }
    }
    super::files::render(app);
}

// ---- Images ------------------------------------------------------------

fn images_open(app: &App) {
    let p = demo_image();
    let o = demo_opened(&p);
    let m = o
        .sector_map
        .as_ref()
        .map(crate::backend::appcore::convert_map);
    let mut st = app.pages.images.state.borrow_mut();
    st.open(p.clone());
    st.set_opened(&p, Ok(o), m);
}

pub fn images_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "images");
    images_open(app);
    super::images::render(app);
}

pub fn images_working(app: &App, ui: &AppWindow) {
    page(app, ui, "images");
    images_open(app);
    {
        let mut st = app.pages.images.state.borrow_mut();
        if let Some(j) = st.job_for("extract", &|_| false) {
            st.start(&j);
            st.event(JobEvent::Fraction(
                Some(0.37),
                "Extracting DCIM/IMG_0412.JPG…".into(),
            ));
        }
    }
    super::images::render(app);
    ui.global::<ImagesState>().set_tab(0);
}

pub fn images_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "images");
    images_open(app);
    {
        let mut st = app.pages.images.state.borrow_mut();
        st.set_filter(crate::images::Filter::Problems);
        if let Some(j) = st.job_for("verify", &|_| false) {
            st.start(&j);
            st.finish(Ok(demo_image_done(&j)));
        }
    }
    super::images::render(app);
    ui.global::<ImagesState>().set_tab(0);
}

pub fn images_map(app: &App, ui: &AppWindow) {
    page(app, ui, "images");
    images_open(app);
    super::images::render(app);
    ui.global::<ImagesState>().set_tab(1);
}

pub fn images_report(app: &App, ui: &AppWindow) {
    images_problems(app, ui);
    ui.global::<ImagesState>().set_tab(3);
}

pub fn images_error(app: &App, ui: &AppWindow) {
    page(app, ui, "images");
    {
        let p = PathBuf::from(DEMO_IMAGES).join("scratched.cue");
        let mut st = app.pages.images.state.borrow_mut();
        st.open(p.clone());
        st.set_opened(
            &p,
            Err("scratched.cue: the cue sheet names scratched.bin, which is not there".into()),
            None,
        );
    }
    super::images::render(app);
}

// ---- Salvage -----------------------------------------------------------

fn salvage_setup(app: &App) {
    let p = demo_image();
    let mut st = app.pages.salvage.state.borrow_mut();
    st.set_photorec_available(true);
    st.set_image(
        p.clone(),
        Some(p.with_extension("iso.map")),
        demo_salvage_out(),
    );
}

pub fn salvage_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "salvage");
    salvage_setup(app);
    super::salvage::render(app);
}

pub fn salvage_working(app: &App, ui: &AppWindow) {
    page(app, ui, "salvage");
    salvage_setup(app);
    {
        let mut st = app.pages.salvage.state.borrow_mut();
        if st.start().is_some() {
            st.event(JobEvent::Fraction(
                Some(0.61),
                "Decoding DCIM/IMG_0412.JPG (3 of 5 damaged files)…".into(),
            ));
        }
    }
    super::salvage::render(app);
}

pub fn salvage_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "salvage");
    salvage_setup(app);
    {
        let mut st = app.pages.salvage.state.borrow_mut();
        if st.start().is_some() {
            let out = demo_salvage_out();
            st.finish(
                Ok(demo_salvaged(&out, false)),
                Some(PathBuf::from(DEMO_IMAGES).join("holiday-salvage-2")),
            );
        }
    }
    super::salvage::render(app);
}

pub fn salvage_error(app: &App, ui: &AppWindow) {
    page(app, ui, "salvage");
    salvage_setup(app);
    {
        let mut st = app.pages.salvage.state.borrow_mut();
        if st.start().is_some() {
            st.finish(
                Err("The results folder is not empty: /home/user/Images/holiday-salvage (choose a new or empty folder)".into()),
                None,
            );
        }
    }
    super::salvage::render(app);
}

// ---- Diagnose ----------------------------------------------------------

fn diagnose(app: &App, node: &str, answer: bool) {
    let mut st = app.pages.diagnose.state.borrow_mut();
    st.set_devices(demo_devices());
    let p = PathBuf::from(node);
    if let Some(i) = st.devices.iter().position(|d| d.node == p) {
        st.select(i);
    }
    if let Some(p) = st.run() {
        if answer {
            st.set_view(demo_diagnosis(&p));
        }
    }
}

pub fn diagnose_idle(app: &App, ui: &AppWindow) {
    page(app, ui, "diagnose");
    app.pages
        .diagnose
        .state
        .borrow_mut()
        .set_devices(demo_devices());
    super::diagnose::render(app);
}

pub fn diagnose_working(app: &App, ui: &AppWindow) {
    page(app, ui, "diagnose");
    diagnose(app, "/dev/sdx", false);
    super::diagnose::render(app);
}

pub fn diagnose_problems(app: &App, ui: &AppWindow) {
    page(app, ui, "diagnose");
    diagnose(app, "/dev/sdx", true);
    super::diagnose::render(app);
}

pub fn diagnose_steps(app: &App, ui: &AppWindow) {
    diagnose_problems(app, ui);
    ui.global::<DiagnoseState>().set_tab(1);
}

pub fn diagnose_error(app: &App, ui: &AppWindow) {
    page(app, ui, "diagnose");
    diagnose(app, "/dev/sr2", true);
    super::diagnose::render(app);
}
