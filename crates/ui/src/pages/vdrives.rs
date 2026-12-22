// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtual drives: put an image or a recovery project in a virtual optical
//! drive that every program sees as a real one, change the disc, eject,
//! remove; open a data track's files without a drive (data mount); start and
//! stop the vdrive service and choose whether it starts at login
//! (docs/VDRIVE.md).
//!
//! Provenance: original code over the CLI library's `vdrive` commands and
//! GTK4/libadwaita.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use drivesalvage_appcore::vdrives::{self, Source, Status, Unit};
use gtk::glib;

use super::Page;
use crate::app::{show_error, Ctx};
use crate::runner;
use crate::widgets;

/// A daemon action run on a worker thread; Ok carries the message to show.
type Work = Box<dyn FnOnce() -> drivesalvage_appcore::Result<String> + Send>;

const IMAGES: &[(&str, &[&str])] = &[
    (
        "Disc images",
        &[
            "*.iso", "*.ISO", "*.cue", "*.CUE", "*.ccd", "*.CCD", "*.bin", "*.BIN", "*.img",
            "*.IMG", "*.mds", "*.MDS", "*.nrg", "*.NRG", "*.chd", "*.CHD",
        ],
    ),
    ("All files", &["*"]),
];
const REPLAY: &[(&str, &[&str])] = &[
    ("Maps and sample stores", &["*.map", "*.mapfile", "*.dsm"]),
    ("All files", &["*"]),
];

const REPLAY_TEXT: &str = "Unreadable sectors of the original fail again, with the errors captured from it: \
     to test recovery settings without wearing the disc. A recovery project (.dsr) replays its own map; \
     otherwise choose a map or sample store. Off: the image is served as it is.";

#[derive(Default)]
struct State {
    image: Option<PathBuf>,
    replay: Option<PathBuf>,
    busy: bool,
    status: Status,
    unit: Unit,
}

fn clear(b: &gtk::ListBox) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Virtual drives",
        "Put a disc image or a recovered disc in a virtual optical drive: players, rippers and installers see it as \
         a real drive (/dev/srN). Or open the files of its data track without a drive. Nothing is written to the image.",
    );
    let state = Rc::new(RefCell::new(State::default()));

    // Service.
    let service = adw::PreferencesGroup::builder().title("Service").build();
    let refresh_btn = widgets::icon_button("view-refresh-symbolic", "Refresh (F5)");
    service.set_header_suffix(Some(&refresh_btn));
    let daemon_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Virtual drive service")
        .subtitle("Checking…")
        .build();
    let daemon_start = widgets::button("Start", None);
    let daemon_stop = widgets::button("Stop", None);
    daemon_stop.set_tooltip_text(Some(
        "The drives leave the system and come back at the next start",
    ));
    for b in [&daemon_start, &daemon_stop] {
        b.set_valign(gtk::Align::Center);
        daemon_row.add_suffix(b);
    }
    let login = adw::SwitchRow::builder()
        .title("Start at login")
        .subtitle("Checking…")
        .build();
    service.add(&daemon_row);
    service.add(&login);
    body.append(&service);

    // Drives and views.
    let drives_group = adw::PreferencesGroup::builder().title("Drives").build();
    let drives = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    drives.update_property(&[gtk::accessible::Property::Label("Virtual drives")]);
    drives_group.add(&drives);
    body.append(&drives_group);
    let views_group = adw::PreferencesGroup::builder()
        .title("Opened files (data mounts)")
        .visible(false)
        .build();
    let views = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    views_group.add(&views);
    body.append(&views_group);

    // Add.
    let add = adw::PreferencesGroup::builder().title("Add").build();
    let image_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Image or recovery project")
        .subtitle("ISO, BIN/CUE, CloneCD, CHD, MDS, NRG… or a backup's disc.dsr folder")
        .build();
    let pick_file = widgets::button("File…", None);
    let pick_dsr = widgets::button("Project…", None);
    for b in [&pick_file, &pick_dsr] {
        b.set_valign(gtk::Align::Center);
        image_row.add_suffix(b);
    }
    let replay = adw::SwitchRow::builder()
        .title("Replay damage")
        .subtitle(REPLAY_TEXT)
        .build();
    let replay_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Damage to replay")
        .subtitle("A project replays its own map; for an image choose a map or sample store")
        .sensitive(false)
        .build();
    let replay_btn = widgets::button("Choose…", None);
    replay_btn.set_valign(gtk::Align::Center);
    replay_row.add_suffix(&replay_btn);
    add.add(&image_row);
    add.add(&replay);
    add.add(&replay_row);
    body.append(&add);
    let mount = widgets::button("_Put in a Virtual Drive", Some("suggested-action"));
    mount.set_tooltip_text(Some("A new virtual drive with this disc (Ctrl+Return)"));
    let data = widgets::button("_Open Its Files", None);
    data.set_tooltip_text(Some(
        "Without a drive: the data track as a read-only file, attached and mounted like a disc image. \
         Unreadable sectors fail to read (never zeros).",
    ));
    body.append(&widgets::button_row(&[&mount, &data]));
    let note = widgets::label("", &["dim-label"]);
    note.set_selectable(true);
    body.append(&note);

    // Rendering.
    let render: Rc<RefCell<Box<dyn Fn()>>> = Rc::new(RefCell::new(Box::new(|| {})));
    let reload: Rc<dyn Fn()> = {
        let (state, render) = (state.clone(), render.clone());
        Rc::new(move || {
            let (state, render) = (state.clone(), render.clone());
            runner::background(
                || (vdrives::status(), vdrives::unit_status()),
                move |(s, unit)| {
                    {
                        let mut st = state.borrow_mut();
                        st.unit = unit;
                        match s {
                            Ok(s) => st.status = s,
                            Err(e) => {
                                st.status = Status::default();
                                eprintln!("vdrive status: {e}");
                            }
                        }
                    }
                    (render.borrow())();
                },
            );
        })
    };
    // Run an action on a worker; show its message or error, then reload.
    let act: Rc<dyn Fn(&'static str, Work)> = {
        let (ctx, state, reload, render, note) = (
            ctx.clone(),
            state.clone(),
            reload.clone(),
            render.clone(),
            note.clone(),
        );
        Rc::new(move |what, work| {
            if state.borrow().busy {
                return;
            }
            state.borrow_mut().busy = true;
            (render.borrow())();
            note.set_text(&format!("{what}…"));
            let (ctx, state, reload, note) =
                (ctx.clone(), state.clone(), reload.clone(), note.clone());
            runner::background(work, move |r| {
                state.borrow_mut().busy = false;
                match r {
                    Ok(m) => {
                        note.set_text(&m);
                        ctx.toast(&m);
                    }
                    Err(e) => {
                        note.set_text("");
                        show_error(&ctx.window, what, &e);
                    }
                }
                reload();
            });
        })
    };
    let unit_guard = Rc::new(Cell::new(false));
    {
        let (
            ctx,
            state,
            drives,
            views,
            views_group,
            daemon_row,
            daemon_start,
            daemon_stop,
            login,
            mount,
            data,
            act,
            unit_guard,
        ) = (
            ctx.clone(),
            state.clone(),
            drives.clone(),
            views.clone(),
            views_group.clone(),
            daemon_row.clone(),
            daemon_start.clone(),
            daemon_stop.clone(),
            login.clone(),
            mount.clone(),
            data.clone(),
            act.clone(),
            unit_guard.clone(),
        );
        *render.borrow_mut() = Box::new(move || {
            let s = state.borrow();
            let idle = !s.busy;
            daemon_row.set_subtitle(if s.status.daemon {
                "Running: it keeps your drives and brings them back at its next start"
            } else {
                "Not running: it starts by itself when you add a drive"
            });
            daemon_start.set_visible(!s.status.daemon);
            daemon_stop.set_visible(s.status.daemon);
            daemon_start.set_sensitive(idle);
            daemon_stop.set_sensitive(idle);
            unit_guard.set(true);
            login.set_active(s.unit.enabled);
            unit_guard.set(false);
            login.set_sensitive(idle && s.unit.installed);
            login.set_subtitle(if s.unit.installed {
                "Brings back your virtual drives when you log in (the systemd user service drivesalvage-vdrive.service)"
            } else {
                "Not available: the service file is not installed (packages put drivesalvage-vdrive.service in /usr/lib/systemd/user/)"
            });
            mount.set_sensitive(idle && s.image.is_some());
            data.set_sensitive(idle && s.image.is_some());
            clear(&drives);
            if s.status.drives.is_empty() {
                drives.append(&adw::ActionRow::builder().title("No virtual drives").build());
            }
            for d in &s.status.drives {
                let title = match &d.block {
                    Some(b) => format!("Drive {} — {b}", d.number),
                    None => format!("Drive {}", d.number),
                };
                let mut sub = vec![d.image.clone(), d.state.clone()];
                if let Some(r) = &d.replay {
                    sub.push(format!("replaying {r}"));
                }
                if let Some(e) = &d.error {
                    sub.push(e.clone());
                }
                let row = adw::ActionRow::builder()
                    .use_markup(false)
                    .title(title)
                    .subtitle(sub.join(" · "))
                    .subtitle_selectable(true)
                    .build();
                row.add_prefix(&gtk::Image::from_icon_name(if d.error.is_some() {
                    "dialog-warning-symbolic"
                } else {
                    "drive-optical-symbolic"
                }));
                let n = d.number;
                let change = widgets::icon_button("media-optical-symbolic", "Change the disc…");
                let tray = if d.tray_open {
                    widgets::icon_button("media-playback-start-symbolic", "Close the tray")
                } else {
                    widgets::icon_button("media-eject-symbolic", "Eject")
                };
                let remove = widgets::icon_button("user-trash-symbolic", "Remove the drive");
                let running = d.error.is_none();
                change.set_sensitive(idle && running);
                tray.set_sensitive(idle && running);
                remove.set_sensitive(idle);
                for b in [&change, &tray, &remove] {
                    row.add_suffix(b);
                }
                {
                    let (ctx, act) = (ctx.clone(), act.clone());
                    change.connect_clicked(move |_| {
                        let act = act.clone();
                        widgets::choose_file(&ctx.window, "Disc for the drive", IMAGES, move |p| {
                            let src = Source::for_app(p, false, None);
                            act(
                                "Change the disc",
                                Box::new(move || vdrives::load(n, Some(&src))),
                            );
                        });
                    });
                }
                {
                    let (act, open) = (act.clone(), d.tray_open);
                    tray.connect_clicked(move |_| {
                        if open {
                            act("Close the tray", Box::new(move || vdrives::load(n, None)));
                        } else {
                            act("Eject", Box::new(move || vdrives::eject(n)));
                        }
                    });
                }
                {
                    let act = act.clone();
                    remove.connect_clicked(move |_| {
                        act("Remove the drive", Box::new(move || vdrives::unmount(n)))
                    });
                }
                drives.append(&row);
            }
            clear(&views);
            views_group.set_visible(!s.status.views.is_empty());
            for v in &s.status.views {
                let mut sub = vec![v.image.clone(), v.track.clone()];
                for (dev, at) in &v.attached {
                    sub.push(if at.is_empty() {
                        format!("{dev} (not mounted)")
                    } else {
                        format!("mounted at {}", at.join(", "))
                    });
                }
                if v.attached.is_empty() {
                    sub.push("file only (not attached)".into());
                }
                if let Some(e) = &v.error {
                    sub.push(e.clone());
                }
                let row = adw::ActionRow::builder()
                    .use_markup(false)
                    .title(&v.file)
                    .subtitle(sub.join(" · "))
                    .subtitle_selectable(true)
                    .build();
                row.add_prefix(&gtk::Image::from_icon_name("folder-open-symbolic"));
                if let Some(at) = v.attached.iter().flat_map(|a| a.1.first()).next() {
                    let open = widgets::icon_button("folder-open-symbolic", "Open the files");
                    let (ctx, at) = (ctx.clone(), PathBuf::from(at));
                    open.connect_clicked(move |_| widgets::open_path(&ctx, &at));
                    row.add_suffix(&open);
                }
                let remove = widgets::icon_button("user-trash-symbolic", "Unmount and remove");
                remove.set_sensitive(idle);
                let (act, id) = (act.clone(), v.id);
                remove.connect_clicked(move |_| {
                    act(
                        "Remove the data mount",
                        Box::new(move || vdrives::data_unmount(id)),
                    )
                });
                row.add_suffix(&remove);
                views.append(&row);
            }
        });
    }
    (render.borrow())();
    reload();

    {
        let (act1, act2) = (act.clone(), act.clone());
        daemon_start
            .connect_clicked(move |_| act1("Start the service", Box::new(vdrives::daemon_start)));
        daemon_stop
            .connect_clicked(move |_| act2("Stop the service", Box::new(vdrives::daemon_stop)));
    }
    {
        let (act, guard) = (act.clone(), unit_guard.clone());
        login.connect_active_notify(move |sw| {
            if guard.get() {
                return;
            }
            let on = sw.is_active();
            act(
                if on {
                    "Start at login"
                } else {
                    "Do not start at login"
                },
                Box::new(move || {
                    vdrives::set_unit(on).map(|_| {
                        if on {
                            "Virtual drives now start at login".to_owned()
                        } else {
                            "Virtual drives no longer start at login".to_owned()
                        }
                    })
                }),
            );
        });
    }
    {
        let (ctx2, state, image_row, render) = (
            ctx.clone(),
            state.clone(),
            image_row.clone(),
            render.clone(),
        );
        pick_file.connect_clicked(move |_| {
            let (state, image_row, render) = (state.clone(), image_row.clone(), render.clone());
            widgets::choose_file(&ctx2.window, "Disc image", IMAGES, move |p| {
                image_row.set_subtitle(&p.display().to_string());
                state.borrow_mut().image = Some(p);
                (render.borrow())();
            });
        });
    }
    {
        let (ctx2, state, image_row, render) = (
            ctx.clone(),
            state.clone(),
            image_row.clone(),
            render.clone(),
        );
        pick_dsr.connect_clicked(move |_| {
            let (state, image_row, render, ctx3) = (
                state.clone(),
                image_row.clone(),
                render.clone(),
                ctx2.clone(),
            );
            widgets::choose_folder(
                &ctx2.window,
                "Choose the disc.dsr folder of a backup",
                move |p| {
                    if p.extension().and_then(|x| x.to_str()) != Some("dsr") {
                        ctx3.toast("Choose the disc.dsr folder inside a backup's job folder");
                        return;
                    }
                    image_row.set_subtitle(&p.display().to_string());
                    state.borrow_mut().image = Some(p);
                    (render.borrow())();
                },
            );
        });
    }
    {
        let replay_row = replay_row.clone();
        replay.connect_active_notify(move |sw| replay_row.set_sensitive(sw.is_active()));
    }
    {
        let (ctx2, state, replay_row) = (ctx.clone(), state.clone(), replay_row.clone());
        replay_btn.connect_clicked(move |_| {
            let (state, replay_row) = (state.clone(), replay_row.clone());
            widgets::choose_file(&ctx2.window, "Damage to replay", REPLAY, move |p| {
                replay_row.set_subtitle(&p.display().to_string());
                state.borrow_mut().replay = Some(p);
            });
        });
    }
    let source = {
        let (state, replay) = (state.clone(), replay.clone());
        move || {
            let s = state.borrow();
            s.image
                .clone()
                .map(|i| Source::for_app(i, replay.is_active(), s.replay.clone()))
        }
    };
    let mount_now: Rc<dyn Fn()> = {
        let (act, source) = (act.clone(), source.clone());
        Rc::new(move || {
            if let Some(src) = source() {
                act(
                    "Put in a virtual drive",
                    Box::new(move || vdrives::mount(&src)),
                );
            }
        })
    };
    {
        let m = mount_now.clone();
        mount.connect_clicked(move |_| m());
    }
    {
        let (ctx2, act, source) = (ctx.clone(), act.clone(), source.clone());
        data.connect_clicked(move |_| {
            let Some(src) = source() else { return };
            let ctx3 = ctx2.clone();
            // A refused attach is not a failure of the view: say what happened
            // in a dialog, keep the view.
            let (tx, rx) = async_channel::bounded::<String>(1);
            glib::spawn_future_local(async move {
                if let Ok(msg) = rx.recv().await {
                    show_error(&ctx3.window, "The files could not be mounted", &msg);
                }
            });
            act(
                "Open the files",
                Box::new(move || {
                    let m = vdrives::data_mount(&src, None)?;
                    Ok(match (&m.refused, m.mounted_at.first()) {
                        (Some(why), _) => {
                            let _ = tx.send_blocking(why.clone());
                            format!("The data track is available as {} (not mounted)", m.file)
                        }
                        (None, Some(at)) => format!("Mounted at {at}"),
                        (None, None) => format!("Available as {}", m.file),
                    })
                }),
            );
        });
    }
    // Keep the list current while the page is shown (a program may eject).
    {
        let (scroll, reload, state) = (scroll.clone(), reload.clone(), state.clone());
        glib::timeout_add_local(Duration::from_secs(3), move || {
            if scroll.is_mapped() && !state.borrow().busy {
                reload();
            }
            glib::ControlFlow::Continue
        });
    }
    // DRIVESALVAGE_UI_VDRIVE_IMAGE preselects an image (screenshots).
    if let Some(p) = std::env::var_os("DRIVESALVAGE_UI_VDRIVE_IMAGE") {
        let p = PathBuf::from(p);
        image_row.set_subtitle(&p.display().to_string());
        state.borrow_mut().image = Some(p);
        (render.borrow())();
    }
    // DRIVESALVAGE_UI_VDRIVE_DATA_MS: press Open Its Files after that many
    // milliseconds (screenshots of a data mount).
    if let Some(ms) = std::env::var("DRIVESALVAGE_UI_VDRIVE_DATA_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        let data = data.clone();
        glib::timeout_add_local_once(Duration::from_millis(ms), move || data.emit_clicked());
    }

    let mut p = Page::new(
        "vdrives",
        "Virtual drives",
        "drive-optical-symbolic",
        scroll,
    );
    {
        let reload = reload.clone();
        p.on_show = Some(Box::new(move || reload()));
    }
    {
        let reload = reload.clone();
        refresh_btn.connect_clicked(move |_| reload());
    }
    p.refresh = Some(Box::new(move || reload()));
    p.start = Some(Box::new(move || mount_now()));
    p
}
