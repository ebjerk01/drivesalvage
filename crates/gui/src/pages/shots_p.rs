// SPDX-License-Identifier: GPL-3.0-or-later
//! Screenshot states of the parity work (phase 4a): the Disc library's
//! live map, presets, notes, catalogue export and service controls; the
//! Audio CD release chooser; the Files page's marks and photo preview. Demo data only; nothing is opened or written.
//!
//! Provenance: original code and made-up data.
#![forbid(unsafe_code)]
#![allow(unused_imports)]

use std::path::PathBuf;

use slint::ComponentHandle;

use crate::app::App;
use crate::backend::demo_library::{
    demo_batch_events, demo_batch_map, demo_library, demo_service, DEMO_LIBRARY,
};
use crate::backend::demo_pages::demo_devices;
use crate::ui::{AppState, AppWindow, LibraryState};

fn page(app: &App, ui: &AppWindow, id: &str) {
    crate::shots::idle(app, ui);
    ui.global::<AppState>().set_page(id.into());
}

// ==== library (begin) ====

fn library(app: &App) {
    let mut st = app.pages.library.state.borrow_mut();
    let root = PathBuf::from(DEMO_LIBRARY);
    st.set_root(root.clone());
    st.set_data(&root, Ok(demo_library()));
    st.set_drives(demo_devices());
    st.select(1);
}

fn show(app: &App, ui: &AppWindow, tab: i32) {
    super::library::render(app);
    ui.global::<LibraryState>().set_tab(tab);
}

/// A one-drive retry batch with its live sector map.
pub fn library_map(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app);
    {
        let mut st = app.pages.library.state.borrow_mut();
        st.toggle_drive(1, false);
        if let Some(o) = st.start_retry() {
            for (d, e) in demo_batch_events(&o.drives).into_iter().take(6) {
                st.event(d, &e);
            }
        }
        for e in demo_batch_map() {
            st.map_event(e);
        }
    }
    show(app, ui, 0);
}

/// Presets: a name typed, the chosen preset can be deleted.
pub fn library_presets(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app);
    {
        let mut st = app.pages.library.state.borrow_mut();
        st.preset = 1;
        st.preset_name = "Box set, 3 passes".into();
    }
    show(app, ui, 0);
}

/// The catalogue with a disc's notes open and the export's verdict.
pub fn library_notes(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app);
    {
        let mut st = app.pages.library.state.borrow_mut();
        st.open_note(true);
        st.note_text = "Box 3, top shelf; the second copy is at my sister's".into();
        st.start_chore(crate::library::Chore::Export(PathBuf::from(
            "/home/user/Archive/catalogue",
        )));
        st.chore_done(Ok(
            "Catalogue page written: 8 discs in /home/user/Archive/catalogue".into(),
        ));
    }
    show(app, ui, 1);
}

/// The background service at work, with its controls.
pub fn library_service(app: &App, ui: &AppWindow) {
    page(app, ui, "library");
    library(app);
    app.pages.library.state.borrow_mut().service = Some(demo_service());
    show(app, ui, 0);
}

// ==== library (end) ====

// ==== audio (begin) ====

/// Several MusicBrainz releases match the disc: the chooser.
pub fn audio_choose(app: &App, ui: &AppWindow) {
    page(app, ui, "audio");
    {
        let mut st = app.pages.audio.state.borrow_mut();
        st.folder = Some("/home/user/Music/Rips".into());
        st.set_drives(demo_devices());
        st.select(0);
        if let Some(node) = st.device().map(|d| d.node.clone()) {
            let disc = app.backend.audio_info(&node);
            st.set_disc(&node, disc);
        }
        st.musicbrainz = true;
        if let Some(node) = st.ask_names() {
            st.set_names(&node, Ok(crate::backend::demo_audio::demo_found_many()));
        }
    }
    super::audio::render(app);
}

// ==== audio (end) ====

// ==== files (begin) ====

/// Two photos marked for one copy; the selected photo's preview.
pub fn files_marked(app: &App, ui: &AppWindow) {
    use drivesalvage_appcore::sources::Detected;
    page(app, ui, "files");
    {
        let mut st = app.pages.files.state.borrow_mut();
        let img = PathBuf::from(crate::backend::demo_pages_b::DEMO_RESCUE)
            .join("failing-usb-2026-12-22/failing-usb.img");
        st.set_image(img.clone());
        st.set_detected(&img, Detected::Raw, Some(img.with_extension("map")));
        if let Some((src, _)) = st.scan() {
            let s = crate::backend::demo_pages_b::demo_scan(&src);
            st.scanned(src, Ok(s));
        }
        // Open the folders down to the photos.
        for _ in 0..4 {
            let rows = st.rows(0, st.len());
            if let Some(r) = rows.iter().find(|r| {
                r.has_children && !r.expanded && (r.name == "DCIM" || r.name.starts_with("202"))
            }) {
                st.toggle(r.index);
            }
        }
        let rows = st.rows(0, st.len());
        let photos: Vec<usize> = rows
            .iter()
            .filter(|r| r.name.ends_with(".JPG") && r.status == "Intact")
            .map(|r| r.index)
            .collect();
        for &i in photos.iter().take(2) {
            st.mark(i);
        }
        if let Some(&i) = photos.first() {
            st.set_current(i);
        }
        if let Some((_, _, node)) = st.preview_request() {
            st.preview_done(node, Ok(crate::backend::demo_pages_b::demo_photo_png(9)));
        }
    }
    super::files::render(app);
}

// ==== files (end) ====
