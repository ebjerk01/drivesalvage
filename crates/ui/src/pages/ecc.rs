// SPDX-License-Identifier: GPL-3.0-or-later
//! Error correction: create error-correction data for an image, build an
//! image with built-in error correction for burning, verify an image, and
//! repair an image or a recovery project with it (docs/ECC.md). Files only:
//! no device is opened.
//!
//! Provenance: original code over `drivesalvage-ecc` (see its sources) and
//! GTK4/libadwaita.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_ui::ecc::{self, Report};
use drivesalvage_ui::{human, Update};

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets::{self, End, JobPanel};

const IMAGES: &[(&str, &[&str])] = &[
    (
        "Images",
        &[
            "*.iso", "*.ISO", "*.bin", "*.BIN", "*.img", "*.IMG", "*.udf",
        ],
    ),
    ("All files", &["*"]),
];
const ECC_FILES: &[(&str, &[&str])] = &[("ECC data", &["*.ecc", "*.ECC"]), ("All files", &["*"])];
const MAPS: &[(&str, &[&str])] = &[("Maps", &["*.map", "*.mapfile"]), ("All files", &["*"])];

#[derive(Default)]
struct State {
    image: Option<PathBuf>,
    ecc: Option<PathBuf>,
    map: Option<PathBuf>,
    job: Option<runner::Job>,
}

type Work = Box<
    dyn FnOnce(
            &std::sync::atomic::AtomicBool,
            &mut dyn FnMut(Update),
        ) -> drivesalvage_ui::Result<Report>
        + Send,
>;

fn sibling(image: &Path, suffix: &str) -> String {
    let stem = image
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".into());
    let ext = image
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_else(|| "iso".into());
    format!("{stem}-{suffix}.{ext}")
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Error correction",
        "Error-correction data lets a damaged copy of an image be repaired later: create it now, while the image \
         is good, and keep it on other media. An image with built-in error correction carries its own, for \
         burning. Only files are read and written; no drive is touched.",
    );
    let state = Rc::new(RefCell::new(State::default()));

    let files = adw::PreferencesGroup::builder().title("Image").build();
    let image_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Image")
        .subtitle("Choose the image to protect, check or repair")
        .build();
    let image_btn = widgets::button("Choose…", None);
    image_btn.set_valign(gtk::Align::Center);
    image_row.add_suffix(&image_btn);
    let ecc_row = adw::ActionRow::builder().use_markup(false).title("Error-correction data").subtitle("Found next to the image (IMAGE.ecc), or inside an image with built-in error correction").build();
    let ecc_btn = widgets::button("Choose…", None);
    ecc_btn.set_valign(gtk::Align::Center);
    let ecc_clear = widgets::icon_button(
        "edit-clear-symbolic",
        "Use the error correction inside the image",
    );
    ecc_clear.set_visible(false);
    ecc_row.add_suffix(&ecc_clear);
    ecc_row.add_suffix(&ecc_btn);
    let map_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Map (optional)")
        .subtitle("A rescue or backup map: its unread areas count as known damage")
        .build();
    let map_btn = widgets::button("Choose…", None);
    map_btn.set_valign(gtk::Align::Center);
    let map_clear = widgets::icon_button("edit-clear-symbolic", "No map");
    map_clear.set_visible(false);
    map_row.add_suffix(&map_clear);
    map_row.add_suffix(&map_btn);
    files.add(&image_row);
    files.add(&ecc_row);
    files.add(&map_row);
    body.append(&files);

    let create_group = adw::PreferencesGroup::builder()
        .title("Protect")
        .description("More redundancy repairs bigger scratches and costs more space.")
        .build();
    let redundancy = adw::ComboRow::builder().title("Redundancy").build();
    redundancy.set_model(Some(&gtk::StringList::new(&ecc::REDUNDANCY.map(|r| r.1))));
    let set_red_subtitle = {
        let r = redundancy.clone();
        move || {
            r.set_subtitle(
                ecc::REDUNDANCY
                    .get(r.selected() as usize)
                    .map_or("", |x| x.2),
            )
        }
    };
    let current = ctx.settings().ecc_redundancy;
    redundancy.set_selected(
        ecc::REDUNDANCY
            .iter()
            .position(|r| r.0 == current)
            .unwrap_or(1) as u32,
    );
    set_red_subtitle();
    redundancy.connect_selected_notify(move |_| set_red_subtitle());
    create_group.add(&redundancy);
    let medium = adw::ComboRow::builder()
        .title("Disc to burn")
        .subtitle("For an image with built-in error correction: as much as fits on this disc")
        .build();
    let media = ecc::media();
    medium.set_model(Some(&gtk::StringList::new(
        &media.iter().map(|m| m.1).collect::<Vec<_>>(),
    )));
    medium.set_selected(media.iter().position(|m| m.0 == "dvd").unwrap_or(0) as u32);
    create_group.add(&medium);
    body.append(&create_group);

    let create = widgets::button("_Create Error-Correction Data…", Some("suggested-action"));
    create.set_tooltip_text(Some(
        "Write IMAGE.ecc next to the image (or where you choose)",
    ));
    let augment = widgets::button("_Image for Burning…", None);
    augment.set_tooltip_text(Some(
        "Write a copy of the image with built-in error correction, sized for the chosen disc",
    ));
    let verify = widgets::button("_Verify", None);
    verify.set_tooltip_text(Some(
        "Check every block of the image against the error-correction data (Ctrl+Return)",
    ));
    let repair = widgets::button("_Repair…", None);
    repair.set_tooltip_text(Some(
        "Write a repaired copy; the image itself is not changed",
    ));
    let project = widgets::button("Repair a Recovery _Project…", None);
    project.set_tooltip_text(Some(
        "Fill the unreadable sectors of a backup's .dsr project from the error-correction data; then re-export it on the Disc backup page",
    ));
    body.append(&widgets::button_row(&[
        &create, &augment, &verify, &repair, &project,
    ]));

    let panel = JobPanel::new();
    body.append(&panel.root);
    let (details_scroll, details) = widgets::text_view(140);
    let expander = gtk::Expander::builder()
        .label("Details")
        .child(&details_scroll)
        .visible(false)
        .build();
    body.append(&expander);

    let refresh = {
        let (state, create, augment, verify, repair, project) = (
            state.clone(),
            create.clone(),
            augment.clone(),
            verify.clone(),
            repair.clone(),
            project.clone(),
        );
        move || {
            let s = state.borrow();
            let idle = s.job.is_none();
            let has = s.image.is_some();
            for b in [&create, &augment, &verify, &repair] {
                b.set_sensitive(idle && has);
            }
            project.set_sensitive(idle);
        }
    };
    let refresh = Rc::new(refresh);
    refresh();

    let set_ecc = {
        let (state, ecc_row, ecc_clear) = (state.clone(), ecc_row.clone(), ecc_clear.clone());
        Rc::new(move |p: Option<PathBuf>| {
            ecc_row.set_subtitle(&match &p {
                Some(p) => p.display().to_string(),
                None => "Inside the image (built-in error correction), if it has some".into(),
            });
            ecc_clear.set_visible(p.is_some());
            state.borrow_mut().ecc = p;
        })
    };
    let set_image = {
        let (state, image_row, set_ecc, refresh) = (
            state.clone(),
            image_row.clone(),
            set_ecc.clone(),
            refresh.clone(),
        );
        Rc::new(move |p: PathBuf| {
            image_row.set_subtitle(&p.display().to_string());
            set_ecc(ecc::find_ecc(&p));
            state.borrow_mut().image = Some(p);
            refresh();
        })
    };
    {
        let (ctx2, set_image) = (ctx.clone(), set_image.clone());
        image_btn.connect_clicked(move |_| {
            let set_image = set_image.clone();
            widgets::choose_file(&ctx2.window, "Image", IMAGES, move |p| set_image(p));
        });
    }
    {
        let (ctx2, set_ecc2) = (ctx.clone(), set_ecc.clone());
        ecc_btn.connect_clicked(move |_| {
            let set_ecc = set_ecc2.clone();
            widgets::choose_file(&ctx2.window, "Error-correction data", ECC_FILES, move |p| {
                set_ecc(Some(p))
            });
        });
        let set_ecc = set_ecc.clone();
        ecc_clear.connect_clicked(move |_| set_ecc(None));
    }
    {
        let (ctx2, state2, map_row2, map_clear2) = (
            ctx.clone(),
            state.clone(),
            map_row.clone(),
            map_clear.clone(),
        );
        map_btn.connect_clicked(move |_| {
            let (state, map_row, map_clear) =
                (state2.clone(), map_row2.clone(), map_clear2.clone());
            widgets::choose_file(&ctx2.window, "Map", MAPS, move |p| {
                map_row.set_subtitle(&p.display().to_string());
                map_clear.set_visible(true);
                state.borrow_mut().map = Some(p);
            });
        });
        let (state, map_row) = (state.clone(), map_row.clone());
        map_clear.connect_clicked(move |b| {
            state.borrow_mut().map = None;
            map_row.set_subtitle("A rescue or backup map: its unread areas count as known damage");
            b.set_visible(false);
        });
    }

    // One runner for every action.
    let run = {
        let (ctx, state, panel, details, expander, refresh) = (
            ctx.clone(),
            state.clone(),
            panel.clone(),
            details.clone(),
            expander.clone(),
            refresh.clone(),
        );
        Rc::new(move |title: &'static str, work: Work| {
            if state.borrow().job.is_some() {
                return;
            }
            panel.start(&format!("{title}…"));
            expander.set_visible(false);
            let (panel2, panel3, state2, details2, expander2, refresh2) = (
                panel.clone(),
                panel.clone(),
                state.clone(),
                details.clone(),
                expander.clone(),
                refresh.clone(),
            );
            let job = runner::job(
                &ctx,
                title,
                move |stop, update| work(stop, update),
                move |u| match u {
                    Update::Step(s) => panel2.step(&s),
                    Update::Fraction(Some(f), t) => panel2.fraction(f, &t),
                    Update::Fraction(None, t) => panel2.busy(&t),
                    _ => {}
                },
                move |r: &drivesalvage_ui::Result<Report>| {
                    state2.borrow_mut().job = None;
                    refresh2();
                    match r {
                        Ok(rep) => {
                            panel3.finish(
                                if rep.ok { End::Clean } else { End::Damaged },
                                &rep.verdict,
                            );
                            if let Some(o) = &rep.output {
                                panel3.step(&format!("Saved as {}", o.display()));
                            }
                            details2.buffer().set_text(&rep.details);
                            expander2.set_visible(true);
                            rep.verdict.clone()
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
            refresh();
        })
    };
    let selected = {
        let state = state.clone();
        move || {
            let s = state.borrow();
            (s.image.clone(), s.ecc.clone(), s.map.clone())
        }
    };
    {
        let (ctx2, run, selected, redundancy) = (
            ctx.clone(),
            run.clone(),
            selected.clone(),
            redundancy.clone(),
        );
        create.connect_clicked(move |_| {
            let (Some(image), _, _) = selected() else {
                return;
            };
            let level = ecc::REDUNDANCY
                .get(redundancy.selected() as usize)
                .map_or("normal", |r| r.0);
            ctx2.update_settings(|s| s.ecc_redundancy = level.into());
            let name = format!(
                "{}.ecc",
                image
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
            let run = run.clone();
            widgets::choose_save(
                &ctx2.window,
                "Save error-correction data",
                &name,
                move |out| {
                    let (image, level) = (image.clone(), level.to_owned());
                    // The file dialog already asked about replacing a file.
                    let force = out.exists();
                    run(
                        "Create error-correction data",
                        Box::new(move |stop, up| {
                            ecc::create(&image, &out, &level, force, stop, up)
                        }),
                    );
                },
            );
        });
    }
    {
        let (ctx2, run, selected, medium) =
            (ctx.clone(), run.clone(), selected.clone(), medium.clone());
        augment.connect_clicked(move |_| {
            let (Some(image), _, _) = selected() else {
                return;
            };
            let m = ecc::media()
                .get(medium.selected() as usize)
                .map_or("dvd", |m| m.0);
            let run = run.clone();
            widgets::choose_save(
                &ctx2.window,
                "Save the image for burning",
                &sibling(&image, "ecc"),
                move |out| {
                    let image = image.clone();
                    run(
                        "Image for burning",
                        Box::new(move |stop, up| ecc::augment(&image, &out, m, stop, up)),
                    );
                },
            );
        });
    }
    let verify_now = {
        let (run, selected) = (run.clone(), selected.clone());
        move || {
            let (Some(image), e, m) = selected() else {
                return;
            };
            run(
                "Verify",
                Box::new(move |stop, up| ecc::verify(&image, e.as_deref(), m.as_deref(), stop, up)),
            );
        }
    };
    let verify_now = Rc::new(verify_now);
    {
        let v = verify_now.clone();
        verify.connect_clicked(move |_| v());
    }
    {
        let (ctx2, run, selected) = (ctx.clone(), run.clone(), selected.clone());
        repair.connect_clicked(move |_| {
            let (Some(image), e, m) = selected() else {
                return;
            };
            let run = run.clone();
            widgets::choose_save(
                &ctx2.window,
                "Save the repaired image",
                &sibling(&image, "repaired"),
                move |out| {
                    let (image, e, m) = (image.clone(), e.clone(), m.clone());
                    if out == image {
                        return;
                    }
                    run(
                        "Repair",
                        Box::new(move |stop, up| {
                            ecc::repair(&image, e.as_deref(), m.as_deref(), &out, stop, up)
                        }),
                    );
                },
            );
        });
    }
    {
        let (ctx2, run, selected) = (ctx.clone(), run.clone(), selected.clone());
        project.connect_clicked(move |_| {
            let (_, e, _) = selected();
            let (run, ctx3) = (run.clone(), ctx2.clone());
            widgets::choose_folder(
                &ctx2.window,
                "Choose the disc.dsr folder of a backup",
                move |p| {
                    if p.extension().and_then(|x| x.to_str()) != Some("dsr") {
                        ctx3.toast("Choose the disc.dsr folder inside a backup's job folder");
                        return;
                    }
                    let e = e.clone();
                    run(
                        "Repair project",
                        Box::new(move |stop, up| ecc::repair_project(&p, e.as_deref(), stop, up)),
                    );
                },
            );
        });
    }
    // DRIVESALVAGE_UI_ECC_IMAGE picks an image at start (screenshots).
    if let Some(p) = std::env::var_os("DRIVESALVAGE_UI_ECC_IMAGE") {
        set_image(PathBuf::from(p));
    }

    let mut p = Page::new("ecc", "Error correction", "security-high-symbolic", scroll);
    p.start = Some(Box::new(move || verify_now()));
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
