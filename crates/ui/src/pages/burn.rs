// SPDX-License-Identifier: GPL-3.0-or-later
//! Burn: write an image or a folder to an optical disc, or an image to a USB
//! stick or memory card (docs/BURN.md, docs/WRITE-IMAGE.md). A dry run comes
//! first and is all this page does unless Writing is on in Settings; the
//! write then needs the identity of the drive and disc (or the stick) typed
//! exactly as the dry run shows it, and one more confirmation.
//!
//! Provenance: original code over the CLI library's `burn` and `write-image`
//! commands and GTK4/libadwaita.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::burn::{self, Plan, Request, Written};
use drivesalvage_appcore::disks::{self, Bus};
use drivesalvage_appcore::{human, Update};
use gtk::glib;

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets::{self, End, JobPanel};

const IMAGES: &[(&str, &[&str])] = &[
    (
        "Images",
        &[
            "*.iso", "*.ISO", "*.cue", "*.CUE", "*.ccd", "*.CCD", "*.img", "*.IMG", "*.raw",
        ],
    ),
    ("All files", &["*"]),
];

#[derive(Default)]
struct State {
    usb: bool,
    source: Option<PathBuf>,
    targets: Vec<(PathBuf, String)>,
    plan: Option<(Request, Plan)>,
    busy: bool,
    job: Option<runner::Job>,
    /// Test hook: the next confirmation question answers itself.
    auto_accept: bool,
}

/// Test hooks that lead to a write (docs/UI.md "For developers and
/// testers"): honoured only together with a fake device root
/// (`DRIVESALVAGE_UI_SYSROOT`, which also keeps every real drive out of the
/// list), never on a normal start. They do not bypass the Writing setting:
/// the Write button stays off without it and the write checks it again.
fn write_hook(name: &str) -> Option<String> {
    std::env::var_os("DRIVESALVAGE_UI_SYSROOT").filter(|v| !v.is_empty())?;
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn clear(g: &adw::PreferencesGroup, rows: &RefCell<Vec<gtk::Widget>>) {
    for r in rows.borrow_mut().drain(..) {
        g.remove(&r);
    }
}

fn row(title: &str, icon: &str, class: Option<&str>) -> adw::ActionRow {
    let r = adw::ActionRow::builder()
        .use_markup(false)
        .title(title)
        .title_lines(0)
        .build();
    let img = gtk::Image::from_icon_name(icon);
    if let Some(c) = class {
        img.add_css_class(c);
    }
    r.add_prefix(&img);
    r
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Burn",
        "Write an image or a folder to a disc, or an image to a USB stick. First a dry run shows what would be \
         written and where; nothing is written unless Writing is turned on in Settings and you type the \
         identity of the drive and disc (or the stick) that the dry run shows.",
    );
    let state = Rc::new(RefCell::new(State::default()));

    let what = adw::PreferencesGroup::builder()
        .title("What and where")
        .build();
    let refresh_btn = widgets::icon_button("view-refresh-symbolic", "Refresh (F5)");
    what.set_header_suffix(Some(&refresh_btn));
    let kind = adw::ComboRow::builder().title("Write to").build();
    kind.set_model(Some(&gtk::StringList::new(&[
        "An optical disc",
        "A USB stick or memory card",
    ])));
    let source_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Source")
        .subtitle("An image (ISO, CUE/BIN, CloneCD) or a folder")
        .build();
    let image_btn = widgets::button("_Image…", None);
    image_btn.set_valign(gtk::Align::Center);
    let folder_btn = widgets::button("_Folder…", None);
    folder_btn.set_valign(gtk::Align::Center);
    source_row.add_suffix(&image_btn);
    source_row.add_suffix(&folder_btn);
    let target = adw::ComboRow::builder().title("Drive").build();
    what.add(&kind);
    what.add(&source_row);
    what.add(&target);
    body.append(&what);

    let opts = adw::PreferencesGroup::builder().title("Options").build();
    let simulate = adw::SwitchRow::builder()
        .title("Test write")
        .subtitle("The drive goes through the motions; nothing is recorded (CD-R/RW and DVD-R/RW)")
        .build();
    let erase = adw::SwitchRow::builder()
        .title("Erase a rewritable disc")
        .subtitle("Needed to blank or overwrite a CD-RW, DVD±RW or BD-RE that holds data")
        .build();
    let multi = adw::SwitchRow::builder()
        .title("Leave the disc appendable")
        .subtitle("Close the session but not the disc (multisession)")
        .build();
    let unmount = adw::SwitchRow::builder()
        .title("Unmount the stick first")
        .subtitle("Its mounted partitions are unmounted after you confirm")
        .visible(false)
        .build();
    let verify = adw::SwitchRow::builder()
        .title("Read back and compare")
        .subtitle("Every block is compared with the source after writing")
        .active(true)
        .build();
    for r in [&simulate, &erase, &multi, &unmount, &verify] {
        opts.add(r);
    }
    body.append(&opts);

    let check_btn = widgets::button("_Dry Run", Some("suggested-action"));
    check_btn.set_tooltip_text(Some(
        "Show what would be written; nothing is written (Ctrl+Return)",
    ));
    body.append(&widgets::button_row(&[&check_btn]));
    let note = widgets::label("", &["dim-label"]);
    body.append(&note);

    // The dry run's plan and the confirmation.
    let plan_group = adw::PreferencesGroup::builder()
        .title("Dry run")
        .visible(false)
        .build();
    body.append(&plan_group);
    let plan_rows: Rc<RefCell<Vec<gtk::Widget>>> = Rc::default();
    let confirm_group = adw::PreferencesGroup::builder()
        .title("Write")
        .visible(false)
        .build();
    let off_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Writing is off")
        .subtitle("Turn on “Allow burning discs and writing USB sticks” in Settings to write")
        .build();
    off_row.add_prefix(&gtk::Image::from_icon_name("changes-prevent-symbolic"));
    let settings_btn = widgets::button("_Settings", None);
    settings_btn.set_valign(gtk::Align::Center);
    off_row.add_suffix(&settings_btn);
    let typed = adw::EntryRow::builder()
        .title("Type the identity shown above")
        .build();
    let write_btn = widgets::button("_Write…", Some("destructive-action"));
    write_btn.set_sensitive(false);
    confirm_group.add(&off_row);
    confirm_group.add(&typed);
    body.append(&confirm_group);
    body.append(&widgets::button_row(&[&write_btn]));
    write_btn.set_visible(false);

    let panel = JobPanel::new();
    body.append(&panel.root);

    // Whether the Write button may be pressed.
    let sync = {
        let (ctx, state, off_row, typed, write_btn, confirm_group, check_btn) = (
            ctx.clone(),
            state.clone(),
            off_row.clone(),
            typed.clone(),
            write_btn.clone(),
            confirm_group.clone(),
            check_btn.clone(),
        );
        move || {
            let s = state.borrow();
            let allowed = ctx.settings().allow_writing;
            let idle = s.job.is_none() && !s.busy;
            check_btn.set_sensitive(idle && s.source.is_some() && !s.targets.is_empty());
            let ok_plan = s.plan.as_ref().filter(|(_, p)| p.ok);
            confirm_group.set_visible(ok_plan.is_some());
            write_btn.set_visible(ok_plan.is_some());
            off_row.set_visible(!allowed);
            typed.set_visible(allowed);
            let matches = ok_plan
                .and_then(|(_, p)| p.identity.as_deref())
                .is_some_and(|id| burn::confirmed(id, &typed.text()));
            write_btn.set_sensitive(idle && allowed && matches);
        }
    };
    let sync = Rc::new(sync);
    {
        let s = sync.clone();
        typed.connect_changed(move |_| s());
        let s2 = sync.clone();
        ctx.on_settings_changed(move |_| s2());
        let ctx2 = ctx.clone();
        settings_btn.connect_clicked(move |_| ctx2.show_page("settings"));
    }

    // Any change makes the dry run stale.
    let invalidate = {
        let (state, plan_group, typed, sync) = (
            state.clone(),
            plan_group.clone(),
            typed.clone(),
            sync.clone(),
        );
        move || {
            state.borrow_mut().plan = None;
            plan_group.set_visible(false);
            typed.set_text("");
            sync();
        }
    };
    let invalidate = Rc::new(invalidate);
    for r in [&simulate, &erase, &multi, &unmount, &verify] {
        let i = invalidate.clone();
        r.connect_active_notify(move |_| i());
    }
    {
        let i = invalidate.clone();
        target.connect_selected_notify(move |_| i());
    }

    // The targets: optical drives, or removable/USB disks that hold no system
    // file system (from sysfs; nothing is opened).
    let env_dev = std::env::var_os("DRIVESALVAGE_UI_BURN_DEVICE").map(PathBuf::from);
    let load = {
        let (state, target, sync) = (state.clone(), target.clone(), sync.clone());
        move |after: Box<dyn FnOnce()>| {
            let usb = state.borrow().usb;
            let (state, target, sync, env_dev) =
                (state.clone(), target.clone(), sync.clone(), env_dev.clone());
            runner::background(
                move || {
                    let mut v: Vec<(PathBuf, String)> = if usb {
                        disks::list()
                            .into_iter()
                            .filter(|d| (d.removable || d.bus == Bus::Usb) && !d.system)
                            .map(|d| {
                                let t = format!("{} ({})", d.title(), d.node.display());
                                (d.node, t)
                            })
                            .collect()
                    } else {
                        disks::optical_drives()
                            .into_iter()
                            .map(|p| {
                                let t = format!("Optical drive ({})", p.display());
                                (p, t)
                            })
                            .collect()
                    };
                    if let Some(e) = env_dev.filter(|_| !usb) {
                        if !v.iter().any(|x| x.0 == e) {
                            let t = format!("{}", e.display());
                            v.insert(0, (e, t));
                        }
                    }
                    v
                },
                move |list| {
                    let titles: Vec<&str> = list.iter().map(|d| d.1.as_str()).collect();
                    target.set_model(Some(&gtk::StringList::new(&titles)));
                    target.set_selected(0);
                    target.set_subtitle(match (list.is_empty(), usb) {
                        (true, false) => "No optical drive found",
                        (true, true) => "No USB stick or memory card found",
                        _ => "",
                    });
                    state.borrow_mut().targets = list;
                    sync();
                    after();
                },
            );
        }
    };
    let load = Rc::new(load);
    {
        let load = load.clone();
        refresh_btn.connect_clicked(move |_| load(Box::new(|| {})));
    }
    {
        let (state, load, invalidate, target, folder_btn, simulate, erase, multi, unmount) = (
            state.clone(),
            load.clone(),
            invalidate.clone(),
            target.clone(),
            folder_btn.clone(),
            simulate.clone(),
            erase.clone(),
            multi.clone(),
            unmount.clone(),
        );
        kind.connect_selected_notify(move |k| {
            let usb = k.selected() == 1;
            state.borrow_mut().usb = usb;
            target.set_title(if usb { "Stick or card" } else { "Drive" });
            folder_btn.set_visible(!usb);
            for r in [&simulate, &erase, &multi] {
                r.set_visible(!usb);
            }
            unmount.set_visible(usb);
            let src_is_dir = state.borrow().source.as_ref().is_some_and(|s| s.is_dir());
            if usb && src_is_dir {
                state.borrow_mut().source = None;
            }
            invalidate();
            load(Box::new(|| {}));
        });
    }
    let set_source = {
        let (state, source_row, invalidate) =
            (state.clone(), source_row.clone(), invalidate.clone());
        Rc::new(move |p: PathBuf| {
            source_row.set_subtitle(&p.display().to_string());
            state.borrow_mut().source = Some(p);
            invalidate();
        })
    };
    {
        let (ctx2, set) = (ctx.clone(), set_source.clone());
        image_btn.connect_clicked(move |_| {
            let set = set.clone();
            widgets::choose_file(&ctx2.window, "Image to write", IMAGES, move |p| set(p));
        });
        let (ctx3, set) = (ctx.clone(), set_source.clone());
        folder_btn.connect_clicked(move |_| {
            let set = set.clone();
            widgets::choose_folder(&ctx3.window, "Folder to burn", move |p| set(p));
        });
    }

    let request = {
        let (state, target, simulate, erase, multi, unmount, verify) = (
            state.clone(),
            target.clone(),
            simulate.clone(),
            erase.clone(),
            multi.clone(),
            unmount.clone(),
            verify.clone(),
        );
        move || -> Option<Request> {
            let s = state.borrow();
            let source = s.source.clone()?;
            let dev = s.targets.get(target.selected() as usize)?.0.clone();
            Some(if s.usb {
                Request::Usb {
                    image: source,
                    target: dev,
                    unmount: unmount.is_active(),
                    verify: verify.is_active(),
                }
            } else {
                Request::Disc {
                    device: dev,
                    source,
                    simulate: simulate.is_active(),
                    erase: erase.is_active(),
                    multisession: multi.is_active(),
                    verify: verify.is_active(),
                    speed: None,
                    write_offset: None,
                }
            })
        }
    };

    // DRIVESALVAGE_UI_BURN_CONFIRM=MS (test hook, with the automatic dry
    // run): types the identity of the first good dry run, presses Write…
    // MS ms later and answers the question with Write.
    let confirm_hook: Rc<std::cell::Cell<Option<u64>>> = Rc::new(std::cell::Cell::new(
        write_hook("DRIVESALVAGE_UI_BURN_CONFIRM")
            .filter(|_| std::env::var_os("DRIVESALVAGE_UI_BURN_DEVICE").is_some())
            .and_then(|v| v.parse().ok()),
    ));
    let show_plan = {
        let (state, plan_group, plan_rows, typed, sync, write_btn, confirm_hook) = (
            state.clone(),
            plan_group.clone(),
            plan_rows.clone(),
            typed.clone(),
            sync.clone(),
            write_btn.clone(),
            confirm_hook.clone(),
        );
        move |req: Request, p: Plan| {
            clear(&plan_group, &plan_rows);
            plan_group.set_title(if p.ok {
                "Dry run: nothing was written"
            } else {
                "Dry run: this cannot be written"
            });
            plan_group.set_description(if p.target.is_empty() {
                None
            } else {
                Some(p.target.as_str())
            });
            let add = |w: adw::ActionRow| {
                plan_group.add(&w);
                plan_rows.borrow_mut().push(w.upcast());
            };
            if let Some(e) = &p.error {
                let mut text = human::error(e);
                if p.needs_erase {
                    text = "The disc holds data: turn on “Erase a rewritable disc” to overwrite it"
                        .into();
                }
                add(row(&text, "dialog-error-symbolic", Some("error")));
            }
            for l in &p.lines {
                add(row(l, "go-next-symbolic", None));
            }
            for (pass, warn, text) in &p.checks {
                let (icon, class) = match (pass, warn) {
                    (false, _) => ("dialog-error-symbolic", "error"),
                    (true, true) => ("dialog-warning-symbolic", "warning"),
                    _ => ("object-select-symbolic", "success"),
                };
                add(row(text, icon, Some(class)));
            }
            if let (true, Some(id)) = (p.ok, &p.identity) {
                let r = row("Identity to type", "dialog-password-symbolic", None);
                r.set_subtitle(id);
                r.set_subtitle_selectable(true);
                r.add_css_class("property");
                add(r);
            }
            plan_group.set_visible(true);
            typed.set_text("");
            let id = p.identity.clone().filter(|_| p.ok);
            state.borrow_mut().plan = Some((req, p));
            sync();
            if let (Some(ms), Some(id)) = (confirm_hook.get(), id) {
                confirm_hook.set(None);
                if typed.is_visible() {
                    typed.set_text(&id);
                }
                let (state, write_btn) = (state.clone(), write_btn.clone());
                glib::timeout_add_local_once(std::time::Duration::from_millis(ms), move || {
                    if write_btn.is_sensitive() {
                        state.borrow_mut().auto_accept = true;
                        write_btn.emit_clicked();
                    } else {
                        eprintln!("burn hook: Write is not available (Writing off?)");
                    }
                });
            }
        }
    };
    let show_plan = Rc::new(show_plan);

    let dry_run = {
        let (ctx, state, note, invalidate, show_plan, sync, request) = (
            ctx.clone(),
            state.clone(),
            note.clone(),
            invalidate.clone(),
            show_plan.clone(),
            sync.clone(),
            Rc::new(request),
        );
        move || {
            if state.borrow().busy || state.borrow().job.is_some() {
                return;
            }
            let Some(req) = request() else { return };
            invalidate();
            state.borrow_mut().busy = true;
            sync();
            note.set_text("Asking the drive about itself and its disc (read-only)…");
            let (state, note, show_plan, sync, ctx) = (
                state.clone(),
                note.clone(),
                show_plan.clone(),
                sync.clone(),
                ctx.clone(),
            );
            let req2 = req.clone();
            runner::background(
                move || burn::dry_run(&req2),
                move |r| {
                    state.borrow_mut().busy = false;
                    note.set_text("");
                    match r {
                        Ok(p) => show_plan(req, p),
                        Err(e) => {
                            sync();
                            crate::app::show_error(&ctx.window, "No dry run", &e);
                        }
                    }
                },
            );
        }
    };
    let dry_run = Rc::new(dry_run);
    {
        let d = dry_run.clone();
        check_btn.connect_clicked(move |_| d());
    }

    // The write: one more question, then a job.
    {
        let (ctx, state, panel, typed, sync, invalidate) = (
            ctx.clone(),
            state.clone(),
            panel.clone(),
            typed.clone(),
            sync.clone(),
            invalidate.clone(),
        );
        write_btn.connect_clicked(move |_| {
            let Some((req, plan)) = state.borrow().plan.clone() else {
                return;
            };
            let Some(id) = plan.identity.clone() else { return };
            let what = match &req {
                Request::Disc { simulate: true, .. } => "Test-write".to_string(),
                Request::Disc { erase: true, .. } => "Erase and write".to_string(),
                Request::Disc { .. } => "Write".to_string(),
                Request::Usb { .. } => "Overwrite".to_string(),
            };
            let d = adw::AlertDialog::new(
                Some(&format!("{what} {id}?")),
                Some(&format!(
                    "{}\n\n{}",
                    plan.target,
                    match &req {
                        Request::Usb { .. } =>
                            "Everything on the stick at the start of the disk is lost.",
                        Request::Disc { simulate: true, .. } => "Nothing is recorded in a test write.",
                        Request::Disc { .. } =>
                            "A disc that is written cannot be unwritten. A stopped burn can leave it unusable.",
                    }
                )),
            );
            d.add_responses(&[("cancel", "_Cancel"), ("write", &format!("_{what}"))]);
            d.set_response_appearance("write", adw::ResponseAppearance::Destructive);
            d.set_default_response(Some("cancel"));
            d.set_close_response("cancel");
            let (ctx2, state2, panel2, typed2, sync2, invalidate2) = (
                ctx.clone(),
                state.clone(),
                panel.clone(),
                typed.clone(),
                sync.clone(),
                invalidate.clone(),
            );
            d.connect_response(Some("write"), move |_, _| {
                let allowed = ctx2.settings().allow_writing;
                let text = typed2.text().to_string();
                let (req, id) = (req.clone(), id.clone());
                panel2.start(&format!("{what}…"));
                let (panel3, panel4, state3, state4, sync3, invalidate3) = (
                    panel2.clone(),
                    panel2.clone(),
                    state2.clone(),
                    state2.clone(),
                    sync2.clone(),
                    invalidate2.clone(),
                );
                // Test hooks: log the progress the panel shows, and
                // DRIVESALVAGE_UI_BURN_CANCEL_AT=F presses Cancel once the
                // write has reached the fraction F.
                let hooked = write_hook("DRIVESALVAGE_UI_BURN_CONFIRM").is_some();
                let cancel_at = std::cell::Cell::new(
                    write_hook("DRIVESALVAGE_UI_BURN_CANCEL_AT").and_then(|v| v.parse::<f64>().ok()),
                );
                let job = runner::job(
                    &ctx2,
                    if matches!(req, Request::Usb { .. }) {
                        "Write image"
                    } else {
                        "Burn"
                    },
                    move |stop, update| burn::write(&req, &id, &text, allowed, stop, update),
                    move |u| {
                        if let Update::Step(t) | Update::Fraction(_, t) = &u {
                            if hooked {
                                eprintln!("burn progress: {t}");
                            }
                        }
                        match u {
                            Update::Step(s) => panel3.step(&s),
                            Update::Fraction(Some(f), t) => {
                                panel3.fraction(f, &t);
                                if cancel_at.get().is_some_and(|c| f >= c) {
                                    cancel_at.set(None);
                                    if let Some(j) = &state4.borrow().job {
                                        eprintln!("burn hook: cancelling at {f:.2}");
                                        j.cancel();
                                        panel3.cancelling();
                                    }
                                }
                            }
                            Update::Fraction(None, t) => panel3.step(&t),
                            _ => {}
                        }
                    },
                    move |r: &drivesalvage_appcore::Result<Written>| {
                        state3.borrow_mut().job = None;
                        // The disc changed: a new write needs a new dry run.
                        invalidate3();
                        sync3();
                        match r {
                            Ok(w) => {
                                let end = if w.stopped { End::Stopped } else { End::of(w.ok) };
                                panel4.finish(end, &w.verdict);
                                w.verdict.clone()
                            }
                            Err(e) => {
                                let e = human::error(e);
                                panel4.finish(End::Stopped, &e);
                                e
                            }
                        }
                    },
                );
                state2.borrow_mut().job = Some(job);
                sync2();
            });
            d.present(Some(&ctx.window));
            if std::mem::take(&mut state.borrow_mut().auto_accept) {
                glib::timeout_add_local_once(std::time::Duration::from_millis(800), move || {
                    d.emit_by_name_with_details::<()>(
                        "response",
                        glib::Quark::from_str("write"),
                        &[&"write"],
                    );
                    d.force_close();
                });
            }
        });
    }

    // DRIVESALVAGE_UI_BURN_DEVICE (a virtual recorder) and
    // DRIVESALVAGE_UI_BURN_SOURCE: preselect both and run the dry run at
    // start (screenshots). Nothing else runs on its own.
    let env_src = std::env::var_os("DRIVESALVAGE_UI_BURN_SOURCE").map(PathBuf::from);
    let auto = std::env::var_os("DRIVESALVAGE_UI_BURN_DEVICE").is_some() && env_src.is_some();
    if let Some(s) = env_src {
        set_source(s);
    }
    if auto {
        let d = dry_run.clone();
        load(Box::new(move || d()));
    } else {
        load(Box::new(|| {}));
    }

    let mut p = Page::new("burn", "Burn", "media-optical-symbolic", scroll);
    p.start = Some(Box::new(move || dry_run()));
    {
        let load = load.clone();
        p.refresh = Some(Box::new(move || load(Box::new(|| {}))));
    }
    let cancel = {
        let (state, panel) = (state.clone(), panel.clone());
        Rc::new(move || {
            if let Some(j) = &state.borrow().job {
                j.cancel();
                panel.cancelling();
            }
        })
    };
    {
        let c = cancel.clone();
        panel.cancel.connect_clicked(move |_| c());
    }
    p.cancel = Some(Box::new(move || cancel()));
    p
}
