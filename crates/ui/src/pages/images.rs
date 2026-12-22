// SPDX-License-Identifier: GPL-3.0-or-later
//! Images: open any supported image to see its layout, sector map and
//! files with their status; extract, convert and verify it.
//!
//! Provenance: original code over the CLI library's `disc` and `formats`
//! commands and GTK4/libadwaita.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::images::{self, Kind, Opened};
use drivesalvage_appcore::{human, Update};

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets::{self, End, FilesPanel, FilesSource, JobPanel, MapView};

const FILTERS: &[(&str, &[&str])] = &[
    (
        "Disc images",
        &[
            "*.iso", "*.ISO", "*.cue", "*.CUE", "*.ccd", "*.CCD", "*.bin", "*.BIN", "*.img",
            "*.IMG", "*.udf", "*.chd", "*.CHD", "*.mds", "*.MDS", "*.mdf", "*.MDF", "*.nrg",
            "*.NRG", "*.cdi", "*.CDI", "*.dmg", "*.vhd", "*.vhdx", "*.isz",
        ],
    ),
    ("All files", &["*"]),
];
const DATS: &[(&str, &[&str])] = &[
    ("DAT files", &["*.dat", "*.DAT", "*.xml"]),
    ("All files", &["*"]),
];
const SCRAM: &[(&str, &[&str])] = &[("redumper dumps", &["*.scram"]), ("All files", &["*"])];

#[derive(Default)]
struct State {
    opened: Option<Opened>,
    job: Option<runner::Job>,
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Images",
        "Open a disc or disk image (ISO, BIN/CUE, CloneCD, CHD, MDS, NRG, CDI, a rescued .img) to see its \
         layout, which sectors were read (when its map is next to it) and which files are intact. Extract, \
         convert or verify it, hash its tracks or check them against a DAT file of a preservation database.",
    );
    let open = widgets::button("_Open Image…", Some("suggested-action"));
    open.add_css_class("pill");
    open.set_tooltip_text(Some("Open an image (Ctrl+O)"));
    let import = widgets::button("_Import redumper Dump…", None);
    import.set_tooltip_text(Some(
        "Turn a redumper dump (.scram with its .toc and .subcode) into BIN/CUE",
    ));
    body.append(&widgets::button_row(&[&open, &import]));

    let empty = adw::StatusPage::builder()
        .icon_name("media-optical-symbolic")
        .title("No image open")
        .description("Open an image, or one a backup or rescue made.")
        .build();
    body.append(&empty);

    let info = adw::PreferencesGroup::builder().title("Image").build();
    let path_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("File")
        .subtitle_selectable(true)
        .build();
    let show_btn = widgets::icon_button("folder-open-symbolic", "Show in its folder");
    path_row.add_suffix(&show_btn);
    info.add(&path_row);
    let map_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Map")
        .subtitle_selectable(true)
        .build();
    info.add(&map_row);
    info.set_visible(false);
    body.append(&info);

    let extract = widgets::button("_Extract Intact Files…", None);
    extract.set_tooltip_text(Some("Copy every intact file into a new folder"));
    let convert = widgets::button("_Convert…", None);
    convert.set_tooltip_text(Some(
        "Write the image as BIN/CUE, ISO, CloneCD, CHD, MDS or NRG (choose under Convert to)",
    ));
    let verify = widgets::button("_Verify", None);
    verify.set_tooltip_text(Some(
        "Check every sector (EDC/ECC, addresses, subchannel CRC)",
    ));
    let hash_btn = widgets::button("_Hashes", None);
    hash_btn.set_tooltip_text(Some(
        "CRC32, MD5 and SHA-1 of every track, as redump.org records them",
    ));
    let dat_btn = widgets::button("Check Against _DAT…", None);
    dat_btn.set_tooltip_text(Some(
        "Compare the tracks with a DAT file you downloaded (redump.org, clrmamepro); nothing is sent",
    ));
    let salvage_btn = widgets::button("_Salvage…", None);
    salvage_btn.set_tooltip_text(Some(
        "What is still usable in the damaged files: previews and shortened copies (Salvage page)",
    ));
    let actions = widgets::button_row(&[
        &extract,
        &convert,
        &verify,
        &hash_btn,
        &dat_btn,
        &salvage_btn,
    ]);
    actions.set_visible(false);
    body.append(&actions);
    let repair = adw::SwitchRow::builder()
        .title("Repair while converting")
        .subtitle("Fix damaged raw sectors with their ECC where possible (every repair is listed)")
        .build();
    let target = adw::ComboRow::builder()
        .title("Convert to")
        .subtitle("The format of a converted copy")
        .build();
    target.set_model(Some(&gtk::StringList::new(
        &images::CONVERT_TARGETS.map(|t| t.1),
    )));
    let conv_group = adw::PreferencesGroup::new();
    conv_group.add(&target);
    conv_group.add(&repair);
    conv_group.set_visible(false);
    body.append(&conv_group);

    let panel = JobPanel::new();
    body.append(&panel.root);
    let map = MapView::new("Sector map");
    map.root.set_visible(false);
    body.append(&map.root);
    let files = FilesPanel::new(ctx);
    body.append(&files.root);
    let note = widgets::label("", &["dim-label"]);
    note.set_visible(false);
    body.append(&note);
    let layout_exp = gtk::Expander::new(Some("Layout"));
    let (layout_scroll, layout_view) = widgets::text_view(160);
    layout_exp.set_child(Some(&layout_scroll));
    layout_exp.set_visible(false);
    body.append(&layout_exp);
    let report_exp = gtk::Expander::new(Some("Report"));
    let (report_scroll, report_view) = widgets::text_view(160);
    report_exp.set_child(Some(&report_scroll));
    report_exp.set_visible(false);
    body.append(&report_exp);

    let state = Rc::new(RefCell::new(State::default()));

    let set_busy = {
        let (open, extract, convert, verify, hash_btn, dat_btn, import) = (
            open.clone(),
            extract.clone(),
            convert.clone(),
            verify.clone(),
            hash_btn.clone(),
            dat_btn.clone(),
            import.clone(),
        );
        move |busy: bool| {
            for b in [
                &open, &extract, &convert, &verify, &hash_btn, &dat_btn, &import,
            ] {
                b.set_sensitive(!busy);
            }
        }
    };
    let set_busy = Rc::new(set_busy);

    let salvage_show = salvage_btn.clone();
    let show = {
        let (
            ctx,
            state,
            empty,
            info,
            path_row,
            map_row,
            actions,
            conv_group,
            map,
            files,
            note,
            layout_exp,
            layout_view,
            verify,
            extract,
        ) = (
            ctx.clone(),
            state.clone(),
            empty.clone(),
            info.clone(),
            path_row.clone(),
            map_row.clone(),
            actions.clone(),
            conv_group.clone(),
            map.clone(),
            files.clone(),
            note.clone(),
            layout_exp.clone(),
            layout_view.clone(),
            verify.clone(),
            extract.clone(),
        );
        move |o: Opened| {
            empty.set_visible(false);
            info.set_visible(true);
            actions.set_visible(true);
            conv_group.set_visible(true);
            path_row.set_subtitle(&o.path.display().to_string());
            map_row.set_subtitle(
                &o.map
                    .as_ref()
                    .map(|m| m.display().to_string())
                    .unwrap_or_else(|| {
                        "None next to the image: every sector counts as read".into()
                    }),
            );
            map.root.set_visible(o.sector_map.is_some());
            map.set(o.sector_map.clone());
            files.set(
                o.files.as_ref(),
                &[],
                FilesSource {
                    image: o.files.as_ref().map(|_| o.path.clone()),
                    map: o.map.clone(),
                    session_start: o.session_start,
                    raw_first_lba: None,
                    extracted: None,
                    suggest_dir: o.path.parent().map(Path::to_owned),
                },
            );
            note.set_visible(o.files_note.is_some());
            note.set_text(o.files_note.as_deref().unwrap_or_default());
            layout_exp.set_visible(true);
            layout_view.buffer().set_text(&o.layout);
            verify.set_visible(matches!(
                o.kind,
                Kind::Cue | Kind::Ccd | Kind::Bin | Kind::Iso
            ));
            extract.set_sensitive(o.files.is_some());
            salvage_show.set_visible(o.files.is_some());
            ctx.toast(&format!(
                "Opened {}",
                o.path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            ));
            state.borrow_mut().opened = Some(o);
        }
    };
    let show = Rc::new(show);
    let load = {
        let (ctx, show, panel, set_busy) =
            (ctx.clone(), show.clone(), panel.clone(), set_busy.clone());
        move |p: PathBuf| {
            panel.root.set_visible(true);
            panel.start("Opening…");
            panel.cancel.set_sensitive(false);
            set_busy(true);
            let (ctx2, show, panel, set_busy) =
                (ctx.clone(), show.clone(), panel.clone(), set_busy.clone());
            runner::background(
                move || images::open(&p),
                move |r| {
                    set_busy(false);
                    match r {
                        Ok(o) => {
                            panel.root.set_visible(false);
                            show(o);
                        }
                        Err(e) => {
                            panel.finish(End::Stopped, &e);
                            crate::app::show_error(&ctx2.window, "Cannot open the image", &e);
                        }
                    }
                },
            );
        }
    };
    let load = Rc::new(load);
    let pick = {
        let (ctx, load) = (ctx.clone(), load.clone());
        move || {
            let load = load.clone();
            widgets::choose_file(&ctx.window, "Open an image", FILTERS, move |p| load(p));
        }
    };
    let pick = Rc::new(pick);
    {
        let pick = pick.clone();
        open.connect_clicked(move |_| pick());
    }
    {
        let (ctx2, state) = (ctx.clone(), state.clone());
        show_btn.connect_clicked(move |_| {
            if let Some(o) = &state.borrow().opened {
                widgets::open_containing(&ctx2, &o.path);
            }
        });
    }

    // A job of this page, with the shared panel and the report view.
    type Work = Box<
        dyn FnOnce(
                &std::sync::atomic::AtomicBool,
                &mut dyn FnMut(Update),
            ) -> Result<(bool, String, String, Option<PathBuf>), String>
            + Send,
    >;
    let run_job = {
        let (ctx, state, panel, report_exp, report_view, set_busy, files) = (
            ctx.clone(),
            state.clone(),
            panel.clone(),
            report_exp.clone(),
            report_view.clone(),
            set_busy.clone(),
            files.clone(),
        );
        move |title: &'static str, work: Work| {
            panel.start(title);
            set_busy(true);
            let panel2 = panel.clone();
            let (panel3, state2, report_exp, report_view, set_busy, files) = (
                panel.clone(),
                state.clone(),
                report_exp.clone(),
                report_view.clone(),
                set_busy.clone(),
                files.clone(),
            );
            let job = runner::job(
                &ctx,
                title,
                move |stop, update| work(stop, update),
                move |u| match u {
                    Update::Step(s) => panel2.busy(&s),
                    Update::Fraction(Some(f), t) => panel2.fraction(f, &t),
                    Update::Fraction(None, t) => panel2.busy(&t),
                    _ => {}
                },
                move |r| {
                    state2.borrow_mut().job = None;
                    set_busy(false);
                    match r {
                        Ok((ok, verdict, text, extracted)) => {
                            panel3.finish(End::of(*ok), verdict);
                            if !text.is_empty() {
                                report_exp.set_visible(true);
                                report_exp.set_expanded(true);
                                report_view.buffer().set_text(text);
                            }
                            if let Some(d) = extracted {
                                files.set_extracted(d.clone());
                            }
                            verdict.clone()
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
    let run_job = Rc::new(run_job);

    {
        let (ctx2, state, run_job) = (ctx.clone(), state.clone(), run_job.clone());
        extract.connect_clicked(move |_| {
            let Some(o) = state.borrow().opened.clone() else {
                return;
            };
            let run_job = run_job.clone();
            widgets::choose_folder(&ctx2.window, "Extract intact files into…", move |dir| {
                let stem = o
                    .path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "image".into());
                let mut dest = dir.join(format!("{stem}-files"));
                let mut n = 2;
                while dest.exists() {
                    dest = dir.join(format!("{stem}-files-{n}"));
                    n += 1;
                }
                let o = o.clone();
                run_job(
                    "Extract files",
                    Box::new(move |stop, update| {
                        let x = images::extract(
                            &o.path,
                            o.map.as_deref(),
                            images::View {
                                session_start: o.session_start,
                                raw_first_lba: None,
                            },
                            &dest,
                            false,
                            stop,
                            update,
                        )?;
                        Ok((
                            x.errors.is_empty(),
                            x.verdict(),
                            x.errors.join("\n"),
                            Some(dest),
                        ))
                    }),
                );
            });
        });
    }
    {
        let (ctx2, state, run_job, repair, target) = (
            ctx.clone(),
            state.clone(),
            run_job.clone(),
            repair.clone(),
            target.clone(),
        );
        convert.connect_clicked(move |_| {
            let Some(o) = state.borrow().opened.clone() else {
                return;
            };
            let run_job = run_job.clone();
            let repair = repair.is_active();
            let (ext, title) = images::CONVERT_TARGETS
                .get(target.selected() as usize)
                .copied()
                .unwrap_or(("cue", "BIN/CUE"));
            let stem = o
                .path
                .file_stem()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_else(|| "image".into());
            widgets::choose_save(
                &ctx2.window,
                &format!("Convert to {title}"),
                &format!("{stem}.{ext}"),
                move |out| {
                    // The format follows the extension: keep the chosen one.
                    let out = if out.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext)) {
                        out
                    } else {
                        PathBuf::from(format!("{}.{ext}", out.display()))
                    };
                    let input = o.path.clone();
                    run_job(
                        "Convert image",
                        Box::new(move |stop, update| {
                            let r = images::convert(&input, &out, repair, stop, update)?;
                            Ok((r.ok, r.verdict, r.text, None))
                        }),
                    );
                },
            );
        });
    }
    {
        let (state, run_job) = (state.clone(), run_job.clone());
        verify.connect_clicked(move |_| {
            let Some(o) = state.borrow().opened.clone() else {
                return;
            };
            run_job(
                "Verify image",
                Box::new(move |stop, update| {
                    let r = images::verify(&o.path, stop, update)?;
                    Ok((r.ok, r.verdict, r.text, None))
                }),
            );
        });
    }
    {
        let (state, run_job) = (state.clone(), run_job.clone());
        hash_btn.connect_clicked(move |_| {
            let Some(o) = state.borrow().opened.clone() else {
                return;
            };
            run_job(
                "Hash tracks",
                Box::new(move |stop, update| {
                    let r = images::hashes(&o.path, stop, update)?;
                    Ok((r.ok, r.verdict, r.text, None))
                }),
            );
        });
    }
    {
        let (ctx2, state) = (ctx.clone(), state.clone());
        salvage_btn.connect_clicked(move |_| {
            let p = state.borrow().opened.as_ref().map(|o| o.path.clone());
            if let Some(p) = p {
                ctx2.open_with("salvage", Some(&p));
            }
        });
    }
    {
        let (ctx2, state, run_job) = (ctx.clone(), state.clone(), run_job.clone());
        dat_btn.connect_clicked(move |_| {
            let Some(o) = state.borrow().opened.clone() else {
                return;
            };
            let run_job = run_job.clone();
            widgets::choose_file(&ctx2.window, "DAT file", DATS, move |dat| {
                let image = o.path.clone();
                run_job(
                    "Check against a DAT",
                    Box::new(move |stop, update| {
                        let r = images::verify_dat(&image, &dat, stop, update)?;
                        Ok((r.ok, r.verdict, r.text, None))
                    }),
                );
            });
        });
    }
    {
        let (ctx2, run_job) = (ctx.clone(), run_job.clone());
        import.connect_clicked(move |_| {
            let (ctx3, run_job) = (ctx2.clone(), run_job.clone());
            widgets::choose_file(&ctx2.window, "redumper dump (.scram)", SCRAM, move |dump| {
                let run_job = run_job.clone();
                let stem = dump
                    .file_stem()
                    .map(|x| x.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "dump".into());
                widgets::choose_save(
                    &ctx3.window,
                    "Import as (a .cue; the BIN files go beside it)",
                    &format!("{stem}.cue"),
                    move |out| {
                        let dump = dump.clone();
                        run_job(
                            "Import redumper dump",
                            Box::new(move |stop, update| {
                                let r = images::redumper_import(&dump, &out, stop, update)?;
                                Ok((r.ok, r.verdict, r.text, None))
                            }),
                        );
                    },
                );
            });
        });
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

    // DRIVESALVAGE_UI_OPEN opens an image at start (used for screenshots).
    if let Some(p) = std::env::var_os("DRIVESALVAGE_UI_OPEN") {
        load(PathBuf::from(p));
    }
    // DRIVESALVAGE_UI_IMAGES_HASH_MS: press Hashes after that many
    // milliseconds (screenshots).
    if let Some(ms) = std::env::var("DRIVESALVAGE_UI_IMAGES_HASH_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        let h = hash_btn.clone();
        gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(ms), move || {
            h.emit_clicked()
        });
    }

    let mut page = Page::new("images", "Images", "folder-documents-symbolic", scroll);
    page.start = Some(Box::new(move || pick()));
    page.cancel = Some(Box::new(move || cancel()));
    {
        let (state, load) = (state.clone(), load.clone());
        page.refresh = Some(Box::new(move || {
            let p = state.borrow().opened.as_ref().map(|o| o.path.clone());
            if let Some(p) = p {
                load(p);
            }
        }));
    }
    page
}
