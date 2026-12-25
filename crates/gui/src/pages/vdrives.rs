// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtual drives glue: [`crate::vdrives::Vdrives`] to `VdrivesState`; the
//! vdrive service's answers on worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use super::kit_b::{choose, Pick};
use super::{background, list_row, open_path, ss, tone};
use crate::app::App;
use crate::ui::{AppWindow, ListRow, VdrivesState};
use crate::vdrives::{Row, VdAction, Vdrives};

/// The page's dialogs use ids 60 to 69 ([`answer`]).
pub const ASK_STOP: u32 = 60;
/// Remove the selected drive?
pub const ASK_REMOVE: u32 = 61;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Vdrives>,
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app)
        }
    }
}

fn with_b(app: &Rc<App>, f: fn(&App, bool)) -> impl Fn(bool) + 'static {
    let w = Rc::downgrade(app);
    move |v| {
        if let Some(app) = w.upgrade() {
            f(&app, v)
        }
    }
}

fn with_i(app: &Rc<App>, f: fn(&App, usize)) -> impl Fn(i32) + 'static {
    let w = Rc::downgrade(app);
    move |v| {
        if let Some(app) = w.upgrade() {
            f(&app, v.max(0) as usize)
        }
    }
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<VdrivesState>();
    s.on_choose_image(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose an image (ISO, BIN/CUE, CloneCD, CHD, MDS, NRG…)",
            None,
            |app, p| set_image(app, p[0].clone()),
        )
    }));
    s.on_choose_project(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose the disc.dsr folder of a backup",
            None,
            |app, p| {
                if p[0].extension().is_some_and(|e| e == "dsr") {
                    set_image(app, p[0].clone());
                } else {
                    app.error_dialog(
                        "Not a backup project",
                        "Choose the disc.dsr folder inside a backup's job folder",
                    );
                }
            },
        )
    }));
    s.on_set_replay_damage(with_b(app, |app, v| {
        app.pages.vdrives.state.borrow_mut().set_replay_damage(v);
        render(app);
    }));
    s.on_choose_replay(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose the map or sample store to replay",
            None,
            |app, p| {
                app.pages
                    .vdrives
                    .state
                    .borrow_mut()
                    .set_replay(Some(p[0].clone()));
                render(app);
            },
        )
    }));
    s.on_add(with(app, start));
    s.on_data_mount(with(app, |app| {
        let a = app.pages.vdrives.state.borrow_mut().add(true);
        act(app, a);
    }));
    s.on_select_drive(with_i(app, |app, i| {
        app.pages.vdrives.state.borrow_mut().drive = i;
        render(app);
    }));
    s.on_select_view(with_i(app, |app, i| {
        app.pages.vdrives.state.borrow_mut().view = i;
        render(app);
    }));
    s.on_change_disc(with(app, |app| {
        choose(
            app,
            Pick::File,
            "Choose the disc for the drive",
            None,
            |app, p| change_disc(app, p[0].clone()),
        )
    }));
    s.on_tray(with(app, |app| {
        let a = app.pages.vdrives.state.borrow_mut().tray();
        act(app, a);
    }));
    s.on_remove_drive(with(app, |app| {
        let n = app
            .pages
            .vdrives
            .state
            .borrow()
            .selected_drive()
            .map(|d| d.number);
        if let Some(n) = n {
            super::ask(
                app,
                ASK_REMOVE,
                &format!("Remove virtual drive {n}?"),
                "The drive leaves the system; a program reading from it gets an error. The image is not touched.",
                "Remove",
                crate::app::Ask::Careful,
            );
        }
    }));
    s.on_open_view(with(app, |app| {
        let p = app.pages.vdrives.state.borrow().view_folder();
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_remove_view(with(app, |app| {
        let a = app.pages.vdrives.state.borrow_mut().remove_view();
        act(app, a);
    }));
    s.on_daemon_toggle(with(app, |app| {
        let a = app.pages.vdrives.state.borrow_mut().daemon();
        act(app, a);
    }));
    s.on_set_login(with_b(app, |app, v| {
        let a = app.pages.vdrives.state.borrow_mut().set_login(v);
        act(app, a);
        render(app);
    }));
    s.on_refresh(with(app, refresh));
    render(app);
}

/// The page was opened: ask the service.
pub fn shown(app: &App) {
    refresh(app);
}

/// The image or `disc.dsr` project to add.
pub fn set_image(app: &App, p: PathBuf) {
    app.pages.vdrives.state.borrow_mut().set_image(p);
    render(app);
}

/// Put `image` into the selected drive.
pub fn change_disc(app: &App, image: PathBuf) {
    let a = app.pages.vdrives.state.borrow_mut().change(image);
    act(app, a);
}

/// Ctrl+Return or Add drive.
pub fn start(app: &App) {
    let a = app.pages.vdrives.state.borrow_mut().add(false);
    act(app, a);
}

/// Run `a` (from the state machine) and list the drives again after.
fn act(app: &App, a: Option<VdAction>) {
    let Some(a) = a else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "vdrive",
        move || b.vdrives_act(&a),
        |app, r| {
            app.pages.vdrives.state.borrow_mut().done(r);
            refresh(app);
        },
    );
    render(app);
}

/// Every two seconds while the page is shown: list the drives again (a
/// program may have ejected or changed a disc), unless an action runs.
pub fn tick(app: &App) {
    if app.pages.vdrives.state.borrow().busy.is_none() {
        refresh(app);
    }
}

/// Nothing runs long here: each answer comes back at once.
pub fn ask_stop(_app: &App) {}

/// F5: ask the service again.
pub fn refresh(app: &App) {
    {
        let mut st = app.pages.vdrives.state.borrow_mut();
        if st.loading {
            return;
        }
        st.loading = true;
    }
    let b = app.backend.clone();
    background(
        app,
        "vdrive status",
        move || b.vdrives_status(),
        |app, (s, unit)| {
            app.pages.vdrives.state.borrow_mut().set_status(s, unit);
            render(app);
        },
    );
    render(app);
}

/// A dialog of this page (id 60 to 69) was confirmed.
pub fn answer(app: &App, id: u32) {
    if id == ASK_REMOVE {
        let a = app.pages.vdrives.state.borrow_mut().remove_drive();
        act(app, a);
    }
}

fn rows(v: Vec<Option<Row>>, current: usize) -> ModelRc<ListRow> {
    ModelRc::new(VecModel::from(
        v.into_iter()
            .flatten()
            .enumerate()
            .map(|(i, (t, sub, meta, tn, badge))| {
                list_row(i, &t, &sub, &meta, tn, &badge, tn, i == current)
            })
            .collect::<Vec<_>>(),
    ))
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<VdrivesState>();
    let st = app.pages.vdrives.state.borrow();
    let busy = st.busy.is_some();
    s.set_loaded(st.loaded);
    s.set_daemon(st.status.daemon);
    s.set_daemon_text(ss(st.daemon_text()));
    s.set_login(st.unit.enabled);
    s.set_login_available(st.unit.installed);
    s.set_login_text(ss(st.login_text()));
    let nd = st.status.drives.len();
    s.set_drives(rows((0..nd).map(|i| st.drive_row(i)).collect(), st.drive));
    s.set_drive_current(if nd == 0 { -1 } else { st.drive as i32 });
    let nv = st.status.views.len();
    s.set_views(rows((0..nv).map(|i| st.view_row(i)).collect(), st.view));
    s.set_view_current(if nv == 0 { -1 } else { st.view as i32 });
    let d = st.selected_drive();
    s.set_drive_running(d.is_some_and(|d| d.error.is_none()));
    s.set_tray_open(d.is_some_and(|d| d.tray_open));
    s.set_drive_notes(ss(d.map(|d| d.notes.join(" · ")).unwrap_or_default()));
    s.set_view_mounted(st.view_folder().is_some());
    s.set_image(ss(st
        .image
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    s.set_replay_damage(st.replay_damage);
    s.set_replay_text(ss(st.replay_text()));
    let blocker = st.add_blocker();
    s.set_can_add(blocker.is_none());
    s.set_add_hint(ss(blocker.unwrap_or_default()));
    s.set_busy(busy);
    let (w, wt) = st.word();
    s.set_word(ss(w));
    s.set_word_tone(tone(wt));
    let (h, ht) = st.headline();
    s.set_headline(ss(h));
    s.set_headline_tone(tone(ht));
}
