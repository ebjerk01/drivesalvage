// SPDX-License-Identifier: GPL-3.0-or-later
//! Create image: master a folder into an ISO 9660 / Joliet / Rock Ridge / UDF
//! image, optionally bootable (El Torito BIOS/UEFI) and hybrid (MBR/GPT),
//! as ISO or BIN/CUE. Nothing is written to any disc or drive.
//!
//! Provenance: original code over `drivesalvage-master` (see its sources) and
//! GTK4/libadwaita.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use drivesalvage_appcore::images::{self, MasterOptions};
use drivesalvage_appcore::{human, Update};
use gtk::glib;

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets::{self, End, JobPanel};

#[derive(Default)]
struct State {
    folder: Option<PathBuf>,
    output: Option<PathBuf>,
    bios: Option<PathBuf>,
    efi: Option<PathBuf>,
    job: Option<runner::Job>,
    generation: u64,
}

fn file_row(title: &str, subtitle: &str) -> (adw::ActionRow, gtk::Button, gtk::Button) {
    let row = adw::ActionRow::builder()
        .use_markup(false)
        .title(title)
        .subtitle(subtitle)
        .build();
    let pick = widgets::button("Choose…", None);
    pick.set_valign(gtk::Align::Center);
    let clear = widgets::icon_button("edit-clear-symbolic", &format!("Clear: {title}"));
    clear.set_visible(false);
    row.add_suffix(&pick);
    row.add_suffix(&clear);
    (row, pick, clear)
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Create an image",
        "Build a disc image from a folder: ISO 9660 with Joliet and Rock Ridge names, UDF, or both, \
         optionally bootable. The same folder and date always give the same bytes.",
    );
    let what = adw::PreferencesGroup::builder().title("Files").build();
    let (src_row, src_pick, _) = file_row("Folder", "The folder whose contents go into the image");
    what.add(&src_row);
    let (out_row, out_pick, _) = file_row("Image file", "Name it .iso, or .cue for BIN/CUE");
    what.add(&out_row);
    let volid = adw::EntryRow::builder().title("Volume name").build();
    what.add(&volid);
    body.append(&what);

    let fs = adw::PreferencesGroup::builder()
        .title("File systems")
        .description("ISO 9660 is always written unless UDF is chosen alone.")
        .build();
    let joliet = adw::SwitchRow::builder()
        .title("Joliet")
        .subtitle("Long Unicode names for Windows")
        .active(true)
        .build();
    let rr = adw::SwitchRow::builder()
        .title("Rock Ridge")
        .subtitle("Long names, permissions and links for Linux and macOS")
        .active(true)
        .build();
    let level = adw::ComboRow::builder()
        .title("ISO 9660 level")
        .subtitle("Level 3 allows files of 4 GiB and more")
        .model(&gtk::StringList::new(&["1", "2", "3"]))
        .selected(2)
        .build();
    let udf = adw::ComboRow::builder()
        .title("UDF")
        .model(&gtk::StringList::new(&[
            "None", "1.02", "2.01", "2.50", "2.60",
        ]))
        .build();
    let bridge = adw::SwitchRow::builder()
        .title("UDF together with ISO 9660")
        .subtitle("A bridge image that every system can read")
        .active(true)
        .build();
    for w in [
        joliet.upcast_ref::<gtk::Widget>(),
        rr.upcast_ref(),
        level.upcast_ref(),
        udf.upcast_ref(),
        bridge.upcast_ref(),
    ] {
        fs.add(w);
    }
    body.append(&fs);

    let boot = adw::PreferencesGroup::builder()
        .title("Booting")
        .description("Optional. You supply the boot images; nothing is downloaded.")
        .build();
    let (bios_row, bios_pick, bios_clear) = file_row("BIOS boot image", "El Torito, no emulation");
    let (efi_row, efi_pick, efi_clear) =
        file_row("UEFI boot image", "An EFI system partition image (FAT)");
    let hybrid = adw::ComboRow::builder()
        .title("Hybrid partition table")
        .subtitle("Lets the image boot from a USB stick too")
        .model(&gtk::StringList::new(&["None", "MBR", "GPT"]))
        .build();
    boot.add(&bios_row);
    boot.add(&efi_row);
    boot.add(&hybrid);
    body.append(&boot);

    let more = adw::PreferencesGroup::builder()
        .title("Reproducible output")
        .build();
    let date = adw::EntryRow::builder()
        .title("Fixed date (RFC 3339, e.g. 2024-01-01T00:00:00Z); empty: now")
        .build();
    more.add(&date);
    body.append(&more);

    let create = widgets::button("_Create Image", Some("suggested-action"));
    create.add_css_class("pill");
    create.set_sensitive(false);
    body.append(&widgets::button_row(&[&create]));
    let panel = JobPanel::new();
    body.append(&panel.root);
    let prev_exp = gtk::Expander::new(Some("Preview"));
    prev_exp.set_expanded(true);
    let (prev_scroll, prev_view) = widgets::text_view(200);
    prev_exp.set_child(Some(&prev_scroll));
    body.append(&prev_exp);

    let state = Rc::new(RefCell::new(State::default()));
    let options = {
        let (state, volid, joliet, rr, level, udf, bridge, hybrid, date) = (
            state.clone(),
            volid.clone(),
            joliet.clone(),
            rr.clone(),
            level.clone(),
            udf.clone(),
            bridge.clone(),
            hybrid.clone(),
            date.clone(),
        );
        move || -> Option<MasterOptions> {
            let s = state.borrow();
            let folder = s.folder.clone()?;
            let out = s
                .output
                .clone()
                .unwrap_or_else(|| folder.with_extension("iso"));
            let mut o = MasterOptions::new(&folder, &out);
            o.volid = volid.text().to_string();
            o.joliet = joliet.is_active();
            o.rock_ridge = rr.is_active();
            o.iso_level = level.selected() as u8 + 1;
            o.udf = match udf.selected() {
                0 => None,
                i => Some(["1.02", "2.01", "2.50", "2.60"][(i as usize - 1).min(3)].to_owned()),
            };
            o.bridge = bridge.is_active();
            o.boot_bios = s.bios.clone();
            o.boot_efi = s.efi.clone();
            o.hybrid = match hybrid.selected() {
                1 => Some("mbr".into()),
                2 => Some("gpt".into()),
                _ => None,
            };
            o.cue = out
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("cue"));
            let d = date.text();
            o.date = (!d.trim().is_empty()).then(|| d.trim().to_owned());
            Some(o)
        }
    };
    let options = Rc::new(options);
    // The preview (a dry run, which reads the folder) runs on a worker.
    let preview = {
        let (state, prev_view, create, options, bridge, udf) = (
            state.clone(),
            prev_view.clone(),
            create.clone(),
            options.clone(),
            bridge.clone(),
            udf.clone(),
        );
        move || {
            bridge.set_sensitive(udf.selected() != 0);
            let gen = {
                let mut s = state.borrow_mut();
                s.generation += 1;
                s.generation
            };
            let Some(o) = options() else {
                prev_view
                    .buffer()
                    .set_text("Choose a folder to see the layout of the image.");
                create.set_sensitive(false);
                return;
            };
            let (state, prev_view, create) = (state.clone(), prev_view.clone(), create.clone());
            glib::timeout_add_local_once(Duration::from_millis(300), move || {
                if state.borrow().generation != gen {
                    return;
                }
                runner::background(
                    move || images::master_preview(&o),
                    move |r| {
                        let s = state.borrow();
                        if s.generation != gen {
                            return;
                        }
                        let ok = r.is_ok();
                        prev_view.buffer().set_text(&r.unwrap_or_else(|e| e));
                        create.set_sensitive(ok && s.job.is_none() && s.output.is_some());
                        create.set_tooltip_text(Some(if s.output.is_none() {
                            "Choose the image file first"
                        } else if !ok {
                            "Fix the problem shown in the preview"
                        } else {
                            "Write the image (Ctrl+Return)"
                        }));
                    },
                );
            });
        }
    };
    let preview = Rc::new(preview);
    {
        let (ctx2, state, src_row, preview) =
            (ctx.clone(), state.clone(), src_row.clone(), preview.clone());
        src_pick.connect_clicked(move |_| {
            let (state, src_row, preview) = (state.clone(), src_row.clone(), preview.clone());
            widgets::choose_folder(&ctx2.window, "Folder to put into the image", move |p| {
                src_row.set_subtitle(&p.display().to_string());
                state.borrow_mut().folder = Some(p);
                preview();
            });
        });
    }
    {
        let (ctx2, state, out_row, preview) =
            (ctx.clone(), state.clone(), out_row.clone(), preview.clone());
        out_pick.connect_clicked(move |_| {
            let (state, out_row, preview) = (state.clone(), out_row.clone(), preview.clone());
            widgets::choose_save(&ctx2.window, "Save the image as", "image.iso", move |p| {
                out_row.set_subtitle(&p.display().to_string());
                state.borrow_mut().output = Some(p);
                preview();
            });
        });
    }
    for (pick, clear, row, is_bios) in [
        (&bios_pick, &bios_clear, &bios_row, true),
        (&efi_pick, &efi_clear, &efi_row, false),
    ] {
        let (state_for_clear, preview_for_clear) = (state.clone(), preview.clone());
        let (ctx2, state, row2, clear2, preview) = (
            ctx.clone(),
            state.clone(),
            row.clone(),
            clear.clone(),
            preview.clone(),
        );
        pick.connect_clicked(move |_| {
            let (state, row, clear, preview) =
                (state.clone(), row2.clone(), clear2.clone(), preview.clone());
            widgets::choose_file(&ctx2.window, "Boot image", &[], move |p| {
                row.set_subtitle(&p.display().to_string());
                clear.set_visible(true);
                let mut s = state.borrow_mut();
                if is_bios {
                    s.bios = Some(p);
                } else {
                    s.efi = Some(p);
                }
                drop(s);
                preview();
            });
        });
        let (state, row, preview) = (state_for_clear, row.clone(), preview_for_clear);
        clear.connect_clicked(move |b| {
            let mut s = state.borrow_mut();
            if is_bios {
                s.bios = None;
            } else {
                s.efi = None;
            }
            drop(s);
            row.set_subtitle("Not used");
            b.set_visible(false);
            preview();
        });
    }
    for sw in [&joliet, &rr, &bridge] {
        let preview = preview.clone();
        sw.connect_active_notify(move |_| preview());
    }
    for c in [&level, &udf, &hybrid] {
        let preview = preview.clone();
        c.connect_selected_notify(move |_| preview());
    }
    for e in [&volid, &date] {
        let preview = preview.clone();
        e.connect_changed(move |_| preview());
    }
    preview();

    let run = {
        let (ctx, state, panel, create, options) = (
            ctx.clone(),
            state.clone(),
            panel.clone(),
            create.clone(),
            options.clone(),
        );
        move || {
            if !create.is_sensitive() {
                return;
            }
            let Some(o) = options() else { return };
            create.set_sensitive(false);
            panel.start("Writing the image…");
            let (panel2, panel3, state2, create2) =
                (panel.clone(), panel.clone(), state.clone(), create.clone());
            let job = runner::job(
                &ctx,
                "Create image",
                move |stop, update| images::master(&o, stop, update),
                move |u| {
                    if let Update::Step(s) = u {
                        panel2.busy(&s)
                    }
                },
                move |r| {
                    state2.borrow_mut().job = None;
                    create2.set_sensitive(true);
                    match r {
                        Ok(x) => {
                            panel3.finish(End::Clean, &x.verdict);
                            x.verdict.clone()
                        }
                        Err(e) => {
                            let e = human::error(e);
                            panel3.finish(End::Stopped, &e);
                            e
                        }
                    }
                },
            );
            state.borrow_mut().job = Some(job);
        }
    };
    let run = Rc::new(run);
    {
        let run = run.clone();
        create.connect_clicked(move |_| run());
    }
    let cancel = {
        let (state, panel) = (state.clone(), panel.clone());
        move || {
            if let Some(j) = &state.borrow().job {
                j.cancel();
                panel.cancelling();
            }
        }
    };
    let cancel = Rc::new(cancel);
    {
        let cancel = cancel.clone();
        panel.cancel.connect_clicked(move |_| cancel());
    }
    let mut p = Page::new("create", "Create image", "document-new-symbolic", scroll);
    p.start = Some(Box::new(move || run()));
    p.cancel = Some(Box::new(move || cancel()));
    p.refresh = Some(Box::new(move || preview()));
    p
}
