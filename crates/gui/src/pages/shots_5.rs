// SPDX-License-Identifier: GPL-3.0-or-later
//! Screenshot states of the last parity pass (docs/GUI.md): the main menu,
//! the shortcuts sheet, the close guard, the Disc backup page's file
//! filter and Repair with ECC, the Disc library's contents, kinds,
//! duplicates, Read again and weekly check, Audio CD's verified rip,
//! salvage previews in the app, a ZFS volume and the light colour scheme.
//! Demo data only; nothing is opened or written.
//!
//! Provenance: original code and made-up data.
#![forbid(unsafe_code)]

use std::time::Duration;

use slint::ComponentHandle;

use crate::app::App;
use crate::ui::{AppState, AppWindow, BackupState, LibraryState, SalvageState};

/// Let background reads (thumbnails, previews, the weekly check) land.
fn settle(app: &App) {
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(5));
        app.pump();
    }
}

fn backup_done(app: &App, ui: &AppWindow) {
    if let Some((_, f)) = crate::shots::STATES
        .iter()
        .find(|(n, _)| *n == "backup-finished-damage")
    {
        f(app, ui);
    }
    app.render();
}

pub fn app_menu(app: &App, ui: &AppWindow) {
    backup_done(app, ui);
    ui.global::<AppState>().set_menu_shown(true);
}

pub fn app_shortcuts(app: &App, ui: &AppWindow) {
    crate::shots::idle(app, ui);
    ui.global::<AppState>().set_shortcuts_shown(true);
}

pub fn app_close_guard(app: &App, ui: &AppWindow) {
    if let Some((_, f)) = crate::shots::STATES
        .iter()
        .find(|(n, _)| *n == "backup-reading")
    {
        f(app, ui);
    }
    let _ = super::jobs::may_close(app);
}

/// A drive that does not answer during a backup: the banner in the job's
/// panel with "Stop waiting" (made up: no transport is watched here).
pub fn app_stall(app: &App, ui: &AppWindow) {
    if let Some((_, f)) = crate::shots::STATES
        .iter()
        .find(|(n, _)| *n == "backup-reading")
    {
        f(app, ui);
    }
    let n = drivesalvage_transport::StallNotice {
        phase: drivesalvage_transport::StallPhase::Stalled,
        command: "READ (10)",
        opcode: 0x28,
        lba: Some(1_234_567),
        waited: Duration::from_secs(95),
        timeout: Duration::from_secs(30),
    };
    app.show_stall(&drivesalvage_appcore::stall::StallView::Show {
        text: drivesalvage_appcore::stall::app_message(&n),
        stopping: false,
    });
}

pub fn backup_files_filter(app: &App, ui: &AppWindow) {
    backup_done(app, ui);
    super::backup_x::set_filter(app, crate::tree::Filter::Bad);
    app.render();
    ui.global::<BackupState>().set_file_current(1);
}

pub fn backup_repair_ecc(app: &App, ui: &AppWindow) {
    backup_done(app, ui);
    ui.global::<BackupState>().invoke_repair_ecc();
}

/// The catalogue with disc `id` selected.
fn library_disc(app: &App, ui: &AppWindow, id: &str) {
    super::shots::library_catalogue(app, ui);
    {
        let mut st = app.pages.library.state.borrow_mut();
        if let Some(i) =
            (0..st.shown()).find(|&i| st.entry_at(i).is_some_and(|e| e.record.id == id))
        {
            st.select(i);
        }
    }
    super::library::render(app);
    settle(app);
    super::library::render(app);
}

pub fn library_contents(app: &App, ui: &AppWindow) {
    library_disc(app, ui, "d0001");
}

pub fn library_read_again(app: &App, ui: &AppWindow) {
    library_disc(app, ui, "d0002");
}

pub fn library_kind(app: &App, ui: &AppWindow) {
    super::shots::library_catalogue(app, ui);
    app.pages.library.state.borrow_mut().set_kind(1);
    super::library::render(app);
    settle(app);
    super::library::render(app);
}

pub fn library_duplicates(app: &App, ui: &AppWindow) {
    super::shots::library_catalogue(app, ui);
    ui.global::<LibraryState>().invoke_show_duplicates();
}

pub fn library_weekly(app: &App, ui: &AppWindow) {
    super::shots::library_check(app, ui);
    settle(app);
    app.pages.library_x.weekly.set(true);
    super::library::render(app);
}

pub fn audio_verified(app: &App, ui: &AppWindow) {
    super::shots::audio_idle(app, ui);
    app.pages.audio.state.borrow_mut().set_verified(Ok((
        true,
        "Every track matches its checksum: the rip of 12 March is still good".into(),
    )));
    super::audio::render(app);
}

pub fn salvage_preview(app: &App, ui: &AppWindow) {
    super::shots_b::salvage_problems(app, ui);
    let s = ui.global::<SalvageState>();
    s.invoke_rows_window(0, 12);
    if let Some(i) = (0..s.get_row_total()).find(|&i| {
        s.invoke_select_row(i);
        s.get_has_preview()
    }) {
        s.invoke_select_row(i);
    }
    settle(app);
    super::salvage::render(app);
}

pub fn files_zvol(app: &App, ui: &AppWindow) {
    use crate::backend::demo_pages_b::{demo_pool, DEMO_IMAGES};
    crate::shots::idle(app, ui);
    ui.global::<AppState>().set_page("files".into());
    {
        let mut st = app.pages.files.state.borrow_mut();
        st.set_mode(crate::files::Mode::Zfs);
        let members: Vec<std::path::PathBuf> = ["tank-disk1.img", "tank-disk2.img"]
            .iter()
            .map(|n| std::path::Path::new(DEMO_IMAGES).join(n))
            .collect();
        st.add_members(members.clone());
        if st.read_pool().is_some() {
            st.set_pool(&members, Ok(demo_pool(None)));
        }
        let n = st.dataset_options().len();
        st.set_dataset(n - 1);
    }
    super::files::render(app);
}

fn light(app: &App) {
    app.update_settings(|s| s.scheme = drivesalvage_appcore::settings::Scheme::Light);
    app.apply_scheme();
}

pub fn backup_light(app: &App, ui: &AppWindow) {
    backup_done(app, ui);
    light(app);
}

pub fn library_light(app: &App, ui: &AppWindow) {
    library_contents(app, ui);
    light(app);
}

pub fn files_light(app: &App, ui: &AppWindow) {
    super::shots_b::files_problems(app, ui);
    light(app);
}

/// A stall seen from another page: the strip above the page.
pub fn app_stall_elsewhere(app: &App, ui: &AppWindow) {
    app_stall(app, ui);
    ui.global::<AppState>().set_page("worklog".into());
}

/// Burn to a USB stick with the identity typed: the write may start.
pub fn burn_usb_match(app: &App, ui: &AppWindow) {
    super::shots_c::burn_usb(app, ui);
    {
        let mut st = app.pages.burn.state.borrow_mut();
        let id = st.identity().unwrap_or_default().to_owned();
        st.set_typed(&id);
    }
    super::burn::render(app);
}

/// Burn to a USB stick, a wrong identity typed, in the light theme.
pub fn burn_usb_light(app: &App, ui: &AppWindow) {
    super::shots_c::burn_usb(app, ui);
    app.pages.burn.state.borrow_mut().set_typed("sdb");
    super::burn::render(app);
    light(app);
}

/// A confirmation toast (over the sidebar's foot, or the narrow top bar).
pub fn app_toast(app: &App, ui: &AppWindow) {
    backup_done(app, ui);
    app.toast(&crate::backup::Notice {
        text: "Saved 3 damaged files to /home/user/Backups/HOLIDAY_2024-20261222-101500/damaged"
            .into(),
        tone: crate::backup::Tone::Good,
    });
}
