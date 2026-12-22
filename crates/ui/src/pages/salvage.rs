// SPDX-License-Identifier: GPL-3.0-or-later
//! Salvage: what is still usable in the damaged files of a disc image
//! (photos decoded row by row, audio frame by frame), with a preview and a
//! shortened copy of each, and optionally PhotoRec carving the whole image
//! (docs/SALVAGE.md). Files only: no device is opened, and the image and
//! its map are only read.
//!
//! Provenance: original code over the CLI library's `salvage` command and
//! GTK4/libadwaita; PhotoRec is an optional external program run as a black
//! box.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::salvage::{self, Options, Salvaged};
use drivesalvage_appcore::{human, images, Update};

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets::{self, End, JobPanel};

const IMAGES: &[(&str, &[&str])] = &[
    (
        "Disc images",
        &["*.iso", "*.ISO", "*.img", "*.IMG", "*.udf", "*.UDF"],
    ),
    ("All files", &["*"]),
];
const MAPS: &[(&str, &[&str])] = &[("Maps", &["*.map", "*.mapfile"]), ("All files", &["*"])];
/// Rows shown at most (the report has them all).
const MAX_ROWS: usize = 300;
const NO_MAP: &str = "None found: every sector counts as read, so only intact files are previewed";

#[derive(Default)]
struct State {
    image: Option<PathBuf>,
    map: Option<PathBuf>,
    out: Option<PathBuf>,
    result: Option<Salvaged>,
    job: Option<runner::Job>,
}

fn clear(b: &adw::PreferencesGroup, rows: &RefCell<Vec<adw::ActionRow>>) {
    for r in rows.borrow_mut().drain(..) {
        b.remove(&r);
    }
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Salvage",
        "Get what is still usable out of damaged files: the rows of a photo before the damage, the seconds of a \
         song that still play. Each damaged file gets a preview and a shortened copy that ordinary programs \
         open. PhotoRec, when installed, can also carve the whole image. The image and its map are only read; \
         results go into a new folder.",
    );
    let state = Rc::new(RefCell::new(State::default()));

    let files = adw::PreferencesGroup::builder().title("Image").build();
    let image_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Image")
        .subtitle("A disc or partition image from a backup or a rescue")
        .build();
    let image_btn = widgets::button("Choose…", None);
    image_btn.set_valign(gtk::Align::Center);
    image_row.add_suffix(&image_btn);
    let map_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Map")
        .subtitle("Found next to the image; it tells which sectors could not be read")
        .build();
    let map_btn = widgets::button("Choose…", None);
    map_btn.set_valign(gtk::Align::Center);
    map_row.add_suffix(&map_btn);
    let out_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Save results in")
        .subtitle("A new folder next to the image")
        .build();
    let out_btn = widgets::button("Choose…", None);
    out_btn.set_valign(gtk::Align::Center);
    out_row.add_suffix(&out_btn);
    files.add(&image_row);
    files.add(&map_row);
    files.add(&out_row);
    body.append(&files);

    let opts = adw::PreferencesGroup::builder().title("Options").build();
    let all = adw::SwitchRow::builder()
        .title("Preview intact photos and media too")
        .subtitle("Shows that they decode; no copies are made of intact files")
        .build();
    let installed = salvage::photorec_installed();
    let photorec = adw::SwitchRow::builder()
        .title("Carve the whole image with PhotoRec")
        .subtitle(if installed {
            "Finds files the file system no longer lists. Files carved from damaged areas can be corrupt."
        } else {
            "PhotoRec is not installed (package testdisk)"
        })
        .active(installed)
        .sensitive(installed)
        .build();
    opts.add(&all);
    opts.add(&photorec);
    body.append(&opts);

    let start = widgets::button("_Salvage", Some("suggested-action"));
    start.set_tooltip_text(Some("Ctrl+Return"));
    let open_out = widgets::button("_Open Folder", None);
    open_out.set_visible(false);
    let open_carved = widgets::button("Open _Carved Files", None);
    open_carved.set_visible(false);
    body.append(&widgets::button_row(&[&start, &open_out, &open_carved]));

    let panel = JobPanel::new();
    body.append(&panel.root);
    let carved_note = widgets::label("", &["dim-label"]);
    carved_note.set_visible(false);
    body.append(&carved_note);
    let results = adw::PreferencesGroup::builder()
        .title("Files")
        .visible(false)
        .build();
    body.append(&results);
    let result_rows: Rc<RefCell<Vec<adw::ActionRow>>> = Rc::default();

    let refresh = {
        let (state, start, out_row) = (state.clone(), start.clone(), out_row.clone());
        move || {
            let s = state.borrow();
            start.set_sensitive(s.job.is_none() && s.image.is_some());
            if let Some(o) = &s.out {
                out_row.set_subtitle(&o.display().to_string());
            }
        }
    };
    let refresh = Rc::new(refresh);
    refresh();

    let set_map = {
        let (state, map_row) = (state.clone(), map_row.clone());
        Rc::new(move |m: Option<PathBuf>| {
            map_row.set_subtitle(
                &m.as_ref()
                    .map_or(NO_MAP.into(), |m| m.display().to_string()),
            );
            state.borrow_mut().map = m;
        })
    };
    let set_image = {
        let (state, image_row, set_map, refresh) = (
            state.clone(),
            image_row.clone(),
            set_map.clone(),
            refresh.clone(),
        );
        Rc::new(move |p: PathBuf| {
            image_row.set_subtitle(&p.display().to_string());
            set_map(images::find_map(&p));
            {
                let mut s = state.borrow_mut();
                s.out = Some(salvage::default_out(&p));
                s.image = Some(p);
            }
            refresh();
        })
    };
    {
        let (ctx2, set_image) = (ctx.clone(), set_image.clone());
        image_btn.connect_clicked(move |_| {
            let set_image = set_image.clone();
            widgets::choose_file(&ctx2.window, "Image", IMAGES, move |p| set_image(p));
        });
        let (ctx3, set_map) = (ctx.clone(), set_map.clone());
        map_btn.connect_clicked(move |_| {
            let set_map = set_map.clone();
            widgets::choose_file(&ctx3.window, "Map", MAPS, move |p| set_map(Some(p)));
        });
        let (ctx4, state4, refresh4) = (ctx.clone(), state.clone(), refresh.clone());
        out_btn.connect_clicked(move |_| {
            let (state, refresh, ctx5) = (state4.clone(), refresh4.clone(), ctx4.clone());
            widgets::choose_folder(
                &ctx4.window,
                "Save results in (a new or empty folder)",
                move |p| {
                    let empty = std::fs::read_dir(&p)
                        .map(|mut d| d.next().is_none())
                        .unwrap_or(true);
                    if !empty {
                        ctx5.toast("Choose an empty folder: nothing is replaced");
                        return;
                    }
                    state.borrow_mut().out = Some(p);
                    refresh();
                },
            );
        });
    }

    let show = {
        let (ctx, results, result_rows, carved_note, open_out, open_carved) = (
            ctx.clone(),
            results.clone(),
            result_rows.clone(),
            carved_note.clone(),
            open_out.clone(),
            open_carved.clone(),
        );
        move |r: &Salvaged| {
            clear(&results, &result_rows);
            let total = r.rows.len();
            results.set_title(&format!(
                "{} file{}",
                total,
                if total == 1 { "" } else { "s" }
            ));
            results.set_description(if total > MAX_ROWS {
                Some("Only the first rows are shown; salvage-report.json has them all.")
            } else {
                None
            });
            for row in r.rows.iter().take(MAX_ROWS) {
                let mut sub = row.summary.clone();
                if let Some(p) = row.percent.filter(|_| !sub.contains('%')) {
                    sub.push_str(&format!(" · {p:.0} % usable"));
                }
                if let Some(e) = &row.error {
                    sub.push_str(&format!(" · {e}"));
                }
                let a = adw::ActionRow::builder()
                    .use_markup(false)
                    .title(&row.path)
                    .subtitle(&sub)
                    .subtitle_lines(2)
                    .build();
                match &row.preview {
                    Some(p) => {
                        let img = gtk::Image::from_file(p);
                        img.set_pixel_size(48);
                        img.set_tooltip_text(Some("Preview: rows that did not decode are grey"));
                        a.add_prefix(&img);
                    }
                    None => {
                        let img = gtk::Image::from_icon_name(if row.damaged {
                            "dialog-warning-symbolic"
                        } else {
                            "object-select-symbolic"
                        });
                        img.set_pixel_size(48);
                        a.add_prefix(&img);
                    }
                }
                if let Some(p) = &row.preview {
                    let b = widgets::icon_button("image-x-generic-symbolic", "Open the preview");
                    b.set_valign(gtk::Align::Center);
                    let (ctx2, p) = (ctx.clone(), p.clone());
                    b.connect_clicked(move |_| widgets::open_path(&ctx2, &p));
                    a.add_suffix(&b);
                }
                if let Some(p) = &row.partial {
                    let b = widgets::icon_button(
                        "document-open-symbolic",
                        "Open the shortened copy (the part before the damage)",
                    );
                    b.set_valign(gtk::Align::Center);
                    let (ctx2, p) = (ctx.clone(), p.clone());
                    b.connect_clicked(move |_| widgets::open_path(&ctx2, &p));
                    a.add_suffix(&b);
                }
                results.add(&a);
                result_rows.borrow_mut().push(a);
            }
            results.set_visible(total > 0);
            carved_note.set_text(&r.photorec);
            carved_note.set_visible(true);
            open_out.set_visible(r.out.is_dir());
            open_carved.set_visible(r.carved.as_ref().is_some_and(|c| c.is_dir()));
        }
    };
    let show = Rc::new(show);

    let run_now = {
        let (ctx, state, panel, refresh, show, all, photorec, results, carved_note) = (
            ctx.clone(),
            state.clone(),
            panel.clone(),
            refresh.clone(),
            show.clone(),
            all.clone(),
            photorec.clone(),
            results.clone(),
            carved_note.clone(),
        );
        move || {
            let o = {
                let s = state.borrow();
                if s.job.is_some() {
                    return;
                }
                let Some(image) = s.image.clone() else {
                    return;
                };
                Options {
                    out: s
                        .out
                        .clone()
                        .unwrap_or_else(|| salvage::default_out(&image)),
                    image,
                    map: s.map.clone(),
                    all: all.is_active(),
                    photorec: photorec.is_active() && photorec.is_sensitive(),
                }
            };
            panel.start("Salvaging…");
            results.set_visible(false);
            carved_note.set_visible(false);
            let (panel2, panel3, state2, refresh2, show2) = (
                panel.clone(),
                panel.clone(),
                state.clone(),
                refresh.clone(),
                show.clone(),
            );
            let job = runner::job(
                &ctx,
                "Salvage",
                move |stop, update| salvage::run(&o, stop, update),
                move |u| match u {
                    Update::Step(s) => panel2.step(&s),
                    Update::Fraction(Some(f), t) => panel2.fraction(f, &t),
                    Update::Fraction(None, t) => {
                        panel2.busy("Carving…");
                        panel2.step(&t);
                    }
                    _ => {}
                },
                move |r: &drivesalvage_appcore::Result<Salvaged>| {
                    let summary = match r {
                        Ok(s) => {
                            let end = if s.cancelled || !s.errors.is_empty() {
                                End::Stopped
                            } else {
                                End::of(s.ok)
                            };
                            panel3.finish(end, &s.verdict);
                            panel3.step(&format!("Saved in {}", s.out.display()));
                            show2(s);
                            state2.borrow_mut().result = Some(s.clone());
                            s.verdict.clone()
                        }
                        Err(e) => {
                            let e = human::error(e);
                            panel3.finish(End::Stopped, &e);
                            e
                        }
                    };
                    state2.borrow_mut().job = None;
                    // A new run needs a new folder.
                    let image = state2.borrow().image.clone();
                    if let Some(i) = image {
                        state2.borrow_mut().out = Some(salvage::default_out(&i));
                    }
                    refresh2();
                    summary
                },
            );
            state.borrow_mut().job = Some(job);
            refresh();
        }
    };
    let run_now = Rc::new(run_now);
    {
        let r = run_now.clone();
        start.connect_clicked(move |_| r());
    }
    {
        let (ctx2, state2) = (ctx.clone(), state.clone());
        open_out.connect_clicked(move |_| {
            if let Some(r) = &state2.borrow().result {
                widgets::open_path(&ctx2, &r.out);
            }
        });
        let (ctx3, state3) = (ctx.clone(), state.clone());
        open_carved.connect_clicked(move |_| {
            if let Some(c) = state3
                .borrow()
                .result
                .as_ref()
                .and_then(|r| r.carved.clone())
            {
                widgets::open_path(&ctx3, &c);
            }
        });
    }
    // The Images page's Salvage button.
    {
        let set_image = set_image.clone();
        ctx.on_open_with("salvage", move |p: &Path| set_image(p.to_owned()));
    }
    // DRIVESALVAGE_UI_SALVAGE_IMAGE picks an image at start, and
    // DRIVESALVAGE_UI_SALVAGE_RUN=1 starts the salvage (screenshots).
    if let Some(p) = std::env::var_os("DRIVESALVAGE_UI_SALVAGE_IMAGE") {
        set_image(PathBuf::from(p));
        if std::env::var_os("DRIVESALVAGE_UI_SALVAGE_RUN").is_some() {
            photorec.set_active(false);
            run_now();
        }
    }

    let mut p = Page::new("salvage", "Salvage", "image-x-generic-symbolic", scroll);
    p.start = Some(Box::new(move || run_now()));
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
