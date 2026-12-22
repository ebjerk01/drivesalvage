// SPDX-License-Identifier: GPL-3.0-or-later
//! The "Check Library…" dialog of the Disc library page: re-hash what is
//! archived and say what changed, went missing or cannot be read. Thin GTK
//! over `drivesalvage_appcore::library_check`.
//!
//! Provenance: original code over GTK4/libadwaita.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::library_check::{self, Choice, DUE_DAYS};
use drivesalvage_appcore::Update;
use gtk::glib;

use crate::app::Ctx;
use crate::widgets::{self, End, JobPanel};

const TEXT: &str = "Reads every archived image and extracted file again and compares it with \
    the checksum taken when it was archived, to find files that changed on the storage (bit rot), \
    went missing or cannot be read. Only reads, unless you let it repair. A stopped check goes on \
    where it stopped.";

/// Opens the dialog when `button` is clicked, for the library in
/// `library_path`. `DRIVESALVAGE_UI_LIBRARY_CHECK=1` opens it once the page
/// is up, `=run` also starts the check (screenshots).
pub fn attach(ctx: &Ctx, button: &gtk::Button, library_path: Rc<RefCell<Option<PathBuf>>>) {
    let open = {
        let ctx = ctx.clone();
        Rc::new(move |run: bool| {
            if let Some(root) = library_path.borrow().clone() {
                dialog(&ctx, root, run);
            }
        })
    };
    {
        let open = open.clone();
        button.connect_clicked(move |_| open(false));
    }
    if let Ok(v) = std::env::var("DRIVESALVAGE_UI_LIBRARY_CHECK") {
        glib::timeout_add_local_once(std::time::Duration::from_millis(800), move || {
            open(v == "run")
        });
    }
}

fn dialog(ctx: &Ctx, root: PathBuf, run: bool) {
    let d = adw::Dialog::builder()
        .title("Check Library")
        .content_width(640)
        .content_height(680)
        .build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    let (sc, body) = widgets::page_body();
    let intro = widgets::label(TEXT, &["dim-label"]);
    // Not selectable: it would take the dialog's first focus and show all
    // of its text selected.
    intro.set_selectable(false);
    body.append(&intro);

    let opts = adw::PreferencesGroup::new();
    let c = Choice::default();
    let due = adw::SwitchRow::builder()
        .title(format!("Only discs not checked in {DUE_DAYS} days"))
        .active(c.only_due)
        .build();
    let repair = adw::SwitchRow::builder()
        .title("Repair damaged images into a copy")
        .subtitle("With their error-correction data; the original is kept")
        .active(c.repair_copies)
        .build();
    let ecc = adw::SwitchRow::builder()
        .title("Add error-correction data")
        .subtitle("For images that have none, after they checked out (about 14 % more space)")
        .active(c.create_ecc)
        .build();
    opts.add(&due);
    opts.add(&repair);
    opts.add(&ecc);
    body.append(&opts);
    if let Some(t) = library_check::unfinished(&root) {
        body.append(&widgets::label(&t, &["dim-label"]));
    }
    let start = widgets::button("_Check", Some("suggested-action"));
    start.set_halign(gtk::Align::Start);
    body.append(&start);
    let panel = JobPanel::new();
    body.append(&panel.root);
    let (result_scroll, result) = widgets::text_view(220);
    result_scroll.set_visible(false);
    body.append(&result_scroll);

    let current: Rc<RefCell<Option<crate::runner::Job>>> = Rc::new(RefCell::new(None));
    {
        let (current, p) = (current.clone(), panel.clone());
        panel.cancel.connect_clicked(move |_| {
            if let Some(j) = current.borrow().as_ref() {
                j.cancel();
                p.cancelling();
            }
        });
    }
    let go = {
        let (ctx, panel, start) = (ctx.clone(), panel.clone(), start.clone());
        let (due, repair, ecc) = (due.clone(), repair.clone(), ecc.clone());
        let (result, result_scroll) = (result.clone(), result_scroll.clone());
        Rc::new(move || {
            let choice = Choice {
                only_due: due.is_active(),
                repair_copies: repair.is_active(),
                create_ecc: ecc.is_active(),
            };
            start.set_sensitive(false);
            result_scroll.set_visible(false);
            panel.start("Checking…");
            let root = root.clone();
            let (p1, p2, start, result, result_scroll) = (
                panel.clone(),
                panel.clone(),
                start.clone(),
                result.clone(),
                result_scroll.clone(),
            );
            let job = crate::runner::job(
                &ctx,
                "Check the library",
                move |stop, update| library_check::run(&root, choice, stop, update),
                move |u| match u {
                    Update::Fraction(Some(f), t) => p1.fraction(f, &t),
                    Update::Fraction(None, t) | Update::Step(t) => p1.busy(&t),
                    _ => {}
                },
                move |r| {
                    start.set_sensitive(true);
                    match r {
                        Ok(rep) => {
                            let verdict = library_check::verdict(rep);
                            let end = if rep.cancelled {
                                End::Stopped
                            } else {
                                End::of(rep.ok())
                            };
                            p2.finish(end, &verdict);
                            result.buffer().set_text(&library_check::details(rep));
                            result_scroll.set_visible(true);
                            verdict
                        }
                        Err(e) => {
                            p2.finish(End::Stopped, e);
                            e.clone()
                        }
                    }
                },
            );
            *current.borrow_mut() = Some(job);
        })
    };
    {
        let go = go.clone();
        start.connect_clicked(move |_| go());
    }
    tv.set_content(Some(&sc));
    d.set_child(Some(&tv));
    d.present(Some(&ctx.window));
    if run {
        go();
    }
}
