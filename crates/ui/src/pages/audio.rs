// SPDX-License-Identifier: GPL-3.0-or-later
//! Audio CD: the disc's tracks and metadata (CD-TEXT, ISRC, catalog number,
//! pregaps, hidden track one audio), a secure rip to FLAC or WAV with the
//! drive's read offset and live per-track status, the AccurateRip check as
//! an explicit opt-in, and verification of a finished rip (docs/AUDIO.md).
//! Only reads: nothing is written to the disc or the drive's settings.
//!
//! Provenance: original code over [`crate::audio`] and GTK4/libadwaita.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_ui::audio::{self, Disc, Live, Offset, RipOptions, Ripped, MODES};
use drivesalvage_ui::{disks, human, Update};

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets::{self, End, JobPanel};

const REPORTS: &[(&str, &[&str])] = &[("Rip reports", &["*.json"]), ("All files", &["*"])];

const AR_TEXT: &str = "Online: asks the AccurateRip database whether other people's rips of this disc \
     match. The request carries only the disc's AccurateRip ID (the track count and checksums of the \
     track layout); no files or audio are sent. Off by default.";

const MB_TEXT: &str = "Online: after the rip, looks the disc up in MusicBrainz and keeps the album and \
     track names in NAME.names.json. Sends only the MusicBrainz disc ID and the track offsets. Off by \
     default.";

#[derive(Default)]
struct S {
    drives: Vec<PathBuf>,
    disc: Option<(PathBuf, Disc)>,
    folder: Option<PathBuf>,
    job: Option<runner::Job>,
    reading: bool,
    /// Track rows by track number, for live status.
    rows: Vec<(u8, adw::ActionRow, gtk::Label)>,
}

fn clear(l: &gtk::ListBox) {
    while let Some(c) = l.first_child() {
        l.remove(&c);
    }
}

fn disc_text(d: &Disc) -> String {
    let audio: Vec<_> = d.tracks.iter().filter(|t| t.audio).collect();
    let length: i64 = audio.iter().map(|t| t.sectors()).sum();
    let mut parts = vec![format!(
        "{} audio track{}, {}",
        audio.len(),
        if audio.len() == 1 { "" } else { "s" },
        audio::duration(length)
    )];
    if d.tracks.len() > audio.len() {
        parts.push(format!("{} data track(s)", d.tracks.len() - audio.len()));
    }
    if d.htoa > 0 {
        parts.push(format!(
            "hidden track one audio {}",
            audio::duration(d.htoa)
        ));
    }
    if let Some(m) = &d.mcn {
        parts.push(format!("catalog {m}"));
    }
    parts.push(format!("AccurateRip ID {}", d.accuraterip_id));
    parts.join(" · ")
}

fn track_subtitle(t: &audio::Track) -> String {
    let mut p = vec![audio::duration(t.sectors())];
    if t.pregap > 0 {
        p.push(format!("pregap {}", audio::duration(t.pregap)));
    }
    if let Some(i) = &t.isrc {
        p.push(format!("ISRC {i}"));
    }
    if t.pre_emphasis {
        p.push("pre-emphasis".into());
    }
    if !t.audio {
        p.push("data track (not ripped)".into());
    }
    p.join(" · ")
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Audio CD",
        "Rip an audio CD securely: the drive's read offset is corrected, every sector is read with its error \
         pointers, doubtful sectors are read again until the reads agree, and every position that could not \
         be confirmed is listed with its time. Only reads: nothing is written to the disc.",
    );
    let state = Rc::new(RefCell::new(S::default()));
    let s0 = ctx.settings();
    // DRIVESALVAGE_UI_AUDIO_DIR: where rips go (tests and screenshots).
    state.borrow_mut().folder = std::env::var_os("DRIVESALVAGE_UI_AUDIO_DIR")
        .map(PathBuf::from)
        .or_else(|| s0.audio_folder.clone())
        .or_else(|| gtk::glib::user_special_dir(gtk::glib::UserDirectory::Music))
        .or_else(|| Some(gtk::glib::home_dir()));

    // Drive and disc.
    let dgroup = adw::PreferencesGroup::builder().title("Disc").build();
    let drive = adw::ComboRow::builder().title("Drive").build();
    let read_btn = widgets::button("_Read Disc", None);
    read_btn.set_valign(gtk::Align::Center);
    read_btn.set_tooltip_text(Some(
        "Read the table of contents, CD-TEXT and sub-channel (no audio yet)",
    ));
    drive.add_suffix(&read_btn);
    let disc_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("No disc read yet")
        .subtitle("Insert an audio CD and press Read Disc")
        .subtitle_lines(0)
        .build();
    dgroup.add(&drive);
    dgroup.add(&disc_row);
    body.append(&dgroup);

    let tgroup = adw::PreferencesGroup::builder().title("Tracks").build();
    let tracks = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    tracks.update_property(&[gtk::accessible::Property::Label("Tracks")]);
    tgroup.add(&tracks);
    tgroup.set_visible(false);
    body.append(&tgroup);

    // Options.
    let ogroup = adw::PreferencesGroup::builder().title("Rip").build();
    let folder_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Folder")
        .build();
    let folder_btn = widgets::button("Choose…", None);
    folder_btn.set_valign(gtk::Align::Center);
    folder_row.add_suffix(&folder_btn);
    let name_row = adw::EntryRow::builder().title("Name").text("disc").build();
    let mode = adw::ComboRow::builder().title("Mode").build();
    mode.set_model(Some(&gtk::StringList::new(&MODES.map(|m| m.1))));
    mode.set_subtitle(MODES[0].2);
    {
        mode.connect_selected_notify(|m| {
            m.set_subtitle(MODES.get(m.selected() as usize).map_or("", |x| x.2));
        });
    }
    let format = adw::ComboRow::builder()
        .title("Format")
        .subtitle("FLAC is lossless and about half the size; WAV plays everywhere")
        .build();
    format.set_model(Some(&gtk::StringList::new(&["FLAC", "WAV"])));
    format.set_selected(if s0.audio_flac { 0 } else { 1 });
    let use_db = adw::SwitchRow::builder()
        .title("Read offset from the drive database")
        .subtitle("Read the disc first")
        .sensitive(false)
        .build();
    let offset = adw::SpinRow::with_range(-44_100.0, 44_100.0, 1.0);
    offset.set_title("Read offset (samples)");
    offset.set_subtitle(
        "The drive's offset correction, e.g. +6 or -472: from its documentation, public lists, or by \
         ripping a disc that is in AccurateRip until it matches",
    );
    offset.set_value(0.0);
    let ar = adw::SwitchRow::builder()
        .title("Check with AccurateRip")
        .subtitle(AR_TEXT)
        .build();
    let mb = adw::SwitchRow::builder()
        .title("Look up names on MusicBrainz")
        .subtitle(MB_TEXT)
        .build();
    for w in [
        folder_row.upcast_ref::<gtk::Widget>(),
        name_row.upcast_ref(),
        mode.upcast_ref(),
        format.upcast_ref(),
        use_db.upcast_ref(),
        offset.upcast_ref(),
        ar.upcast_ref(),
        mb.upcast_ref(),
    ] {
        ogroup.add(w);
    }
    body.append(&ogroup);
    let rip_btn = widgets::button("_Rip", Some("suggested-action"));
    rip_btn.add_css_class("pill");
    rip_btn.set_tooltip_text(Some("Ctrl+Return"));
    rip_btn.set_sensitive(false);
    let verify_btn = widgets::button("_Verify a Rip…", None);
    verify_btn.set_tooltip_text(Some(
        "Recompute the checksums of a finished rip's files and compare them with its report",
    ));
    let open_btn = widgets::button("_Open Folder", None);
    open_btn.set_visible(false);
    body.append(&widgets::button_row(&[&rip_btn, &verify_btn, &open_btn]));
    let panel = JobPanel::new();
    body.append(&panel.root);
    let details = gtk::Expander::new(Some("Details"));
    let (dscroll, dview) = widgets::text_view(160);
    details.set_child(Some(&dscroll));
    details.set_visible(false);
    body.append(&details);

    let show_folder = {
        let (state, folder_row) = (state.clone(), folder_row.clone());
        move || {
            folder_row.set_subtitle(
                &state
                    .borrow()
                    .folder
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            );
        }
    };
    show_folder();
    {
        let (ctx2, state2, show_folder) = (ctx.clone(), state.clone(), Rc::new(show_folder));
        folder_btn.connect_clicked(move |_| {
            let (ctx3, state3, show_folder) = (ctx2.clone(), state2.clone(), show_folder.clone());
            let initial = state2.borrow().folder.clone();
            widgets::choose_folder_in(&ctx2.window, "Rip into", initial.as_deref(), move |p| {
                state3.borrow_mut().folder = Some(p.clone());
                show_folder();
                ctx3.update_settings(|s| s.audio_folder = Some(p.clone()));
            });
        });
    }
    {
        let ctx2 = ctx.clone();
        format.connect_selected_notify(move |f| {
            let flac = f.selected() == 0;
            ctx2.update_settings(|s| s.audio_flac = flac);
        });
    }
    {
        let offset = offset.clone();
        use_db.connect_active_notify(move |u| offset.set_sensitive(!u.is_active()));
    }

    let refresh = {
        let (state, rip_btn, read_btn, verify_btn, open_btn) = (
            state.clone(),
            rip_btn.clone(),
            read_btn.clone(),
            verify_btn.clone(),
            open_btn.clone(),
        );
        move || {
            let s = state.borrow();
            let idle = s.job.is_none() && !s.reading;
            rip_btn.set_sensitive(
                idle && s
                    .disc
                    .as_ref()
                    .is_some_and(|d| d.1.tracks.iter().any(|t| t.audio)),
            );
            read_btn.set_sensitive(idle && !s.drives.is_empty());
            verify_btn.set_sensitive(idle);
            let _ = &open_btn;
        }
    };
    let refresh = Rc::new(refresh);

    let show_disc = {
        let (state, disc_row, tgroup, tracks, use_db, name_row) = (
            state.clone(),
            disc_row.clone(),
            tgroup.clone(),
            tracks.clone(),
            use_db.clone(),
            name_row.clone(),
        );
        move |dev: PathBuf, d: Disc| {
            disc_row.set_title(&match (&d.performer, &d.title) {
                (Some(p), Some(t)) => format!("{p} — {t}"),
                (None, Some(t)) => t.clone(),
                _ => "Audio CD (no CD-TEXT)".into(),
            });
            disc_row.set_subtitle(&format!(
                "{}\n{}{}",
                disc_text(&d),
                d.drive,
                if d.c2 {
                    " · reports C2 error pointers"
                } else {
                    " · no C2 error pointers: secure mode relies on re-reads"
                }
            ));
            clear(&tracks);
            let mut rows = Vec::new();
            for t in &d.tracks {
                let title = match (&t.title, &t.performer) {
                    (Some(x), Some(p)) if Some(p) != d.performer.as_ref() => {
                        format!("{:02}  {x} — {p}", t.number)
                    }
                    (Some(x), _) => format!("{:02}  {x}", t.number),
                    _ => format!("{:02}  Track {}", t.number, t.number),
                };
                let row = adw::ActionRow::builder()
                    .use_markup(false)
                    .title(title)
                    .subtitle(track_subtitle(t))
                    .subtitle_lines(0)
                    .build();
                let status = widgets::label("", &["dim-label"]);
                row.add_suffix(&status);
                tracks.append(&row);
                rows.push((t.number, row, status));
            }
            tgroup.set_visible(true);
            match &d.db_offset {
                Some((o, name)) => {
                    use_db.set_sensitive(true);
                    use_db.set_subtitle(&format!(
                        "{o:+} samples for {name} (seed data from public sources, not yet verified on hardware)"
                    ));
                }
                None => {
                    use_db.set_active(false);
                    use_db.set_sensitive(false);
                    use_db
                        .set_subtitle("This drive is not in the database: enter its offset below");
                }
            }
            name_row.set_text(&audio::default_name(&d));
            let mut s = state.borrow_mut();
            s.rows = rows;
            s.disc = Some((dev, d));
        }
    };
    let show_disc = Rc::new(show_disc);

    let read_disc = {
        let (ctx, state, drive, disc_row, refresh, show_disc) = (
            ctx.clone(),
            state.clone(),
            drive.clone(),
            disc_row.clone(),
            refresh.clone(),
            show_disc.clone(),
        );
        move || {
            let Some(dev) = state
                .borrow()
                .drives
                .get(drive.selected() as usize)
                .cloned()
            else {
                return;
            };
            if state.borrow().reading || state.borrow().job.is_some() {
                return;
            }
            state.borrow_mut().reading = true;
            refresh();
            disc_row.set_subtitle("Reading the table of contents, CD-TEXT and sub-channel…");
            let (ctx, state, disc_row, refresh, show_disc) = (
                ctx.clone(),
                state.clone(),
                disc_row.clone(),
                refresh.clone(),
                show_disc.clone(),
            );
            let d2 = dev.clone();
            runner::background(
                move || audio::info(&d2),
                move |r| {
                    state.borrow_mut().reading = false;
                    match r {
                        Ok(d) => show_disc(dev, d),
                        Err(e) => {
                            state.borrow_mut().disc = None;
                            disc_row.set_title("No audio CD read");
                            disc_row.set_subtitle(&e);
                            ctx.toast("The disc could not be read");
                        }
                    }
                    refresh();
                },
            );
        }
    };
    let read_disc = Rc::new(read_disc);
    {
        let r = read_disc.clone();
        read_btn.connect_clicked(move |_| r());
    }

    // Live per-track status.
    let show_live = {
        let state = state.clone();
        move |l: &Live| {
            let s = state.borrow();
            for t in &l.tracks {
                if let Some((_, row, status)) = s.rows.iter().find(|r| r.0 == t.number) {
                    status.set_text(&t.status);
                    for c in ["success", "warning", "error", "dim-label"] {
                        status.remove_css_class(c);
                    }
                    status.add_css_class(if t.status.starts_with("ok") {
                        "success"
                    } else if t.status.starts_with("suspicious")
                        || t.status.contains("differ")
                        || t.status == "read errors"
                    {
                        "warning"
                    } else {
                        "dim-label"
                    });
                    if !t.suspicious.is_empty() {
                        let base = row.subtitle().unwrap_or_default();
                        let base = base.split("\nSuspicious:").next().unwrap_or_default();
                        row.set_subtitle(&format!(
                            "{base}\nSuspicious: {}",
                            t.suspicious.join("; ")
                        ));
                    }
                }
            }
        }
    };
    let show_live = Rc::new(show_live);

    let rip = {
        let (ctx, state, panel, refresh, show_live, details, dview, open_btn) = (
            ctx.clone(),
            state.clone(),
            panel.clone(),
            refresh.clone(),
            show_live.clone(),
            details.clone(),
            dview.clone(),
            open_btn.clone(),
        );
        let (name_row, mode, format, use_db, offset, ar, mb) = (
            name_row.clone(),
            mode.clone(),
            format.clone(),
            use_db.clone(),
            offset.clone(),
            ar.clone(),
            mb.clone(),
        );
        move || {
            let (dev, disc, folder) = {
                let s = state.borrow();
                if s.job.is_some() || s.reading {
                    return;
                }
                let Some((dev, disc)) = s.disc.clone() else {
                    return;
                };
                let Some(folder) = s.folder.clone() else {
                    return;
                };
                (dev, disc, folder)
            };
            let name = drivesalvage_ui::safe_label(name_row.text().trim());
            let o = RipOptions {
                device: dev,
                dir: folder.join(&name),
                name,
                mode: MODES
                    .get(mode.selected() as usize)
                    .map_or("paranoid", |m| m.0)
                    .into(),
                flac: format.selected() == 0,
                offset: if use_db.is_active() {
                    Offset::Database
                } else {
                    Offset::Manual(offset.value() as i32)
                },
                accuraterip: ar.is_active(),
                names: mb.is_active(),
            };
            panel.start("Ripping…");
            details.set_visible(false);
            open_btn.set_visible(false);
            let (panel2, panel3, state2, refresh2, show_live2, details2, dview2, open_btn2) = (
                panel.clone(),
                panel.clone(),
                state.clone(),
                refresh.clone(),
                show_live.clone(),
                details.clone(),
                dview.clone(),
                open_btn.clone(),
            );
            let show_live3 = show_live2.clone();
            let job = runner::job(
                &ctx,
                "Audio CD rip",
                move |stop, update| audio::rip(&o, &disc, stop, update),
                move |u| match u {
                    Update::Step(s) => panel2.step(&s),
                    Update::Fraction(Some(f), t) => panel2.fraction(f, &t),
                    Update::Fraction(None, t) => panel2.busy(&t),
                    Update::Audio(l) => show_live2(&l),
                    _ => {}
                },
                move |r: &drivesalvage_ui::Result<Ripped>| {
                    let show_live2 = show_live3;
                    state2.borrow_mut().job = None;
                    refresh2();
                    match r {
                        Ok(x) => {
                            show_live2(&x.live);
                            panel3.finish(End::of(x.ok), &x.verdict);
                            panel3.step(&format!("Saved in {}", x.dir.display()));
                            let mut lines = x.live.notes.clone();
                            lines.extend(
                                x.result["notes"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|n| n.as_str().map(str::to_owned)),
                            );
                            for t in &x.live.tracks {
                                lines.push(format!("Track {:02}: {}", t.number, t.status));
                                lines.extend(t.suspicious.iter().map(|p| format!("    {p}")));
                            }
                            if let Some(l) = x.result["log"].as_str() {
                                lines.push(format!("Log: {l}"));
                            }
                            dview2.buffer().set_text(&lines.join("\n"));
                            details2.set_visible(true);
                            open_btn2.set_tooltip_text(Some(&x.dir.display().to_string()));
                            open_btn2.set_visible(true);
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
            refresh();
        }
    };
    let rip = Rc::new(rip);
    {
        let r = rip.clone();
        rip_btn.connect_clicked(move |_| r());
    }
    {
        let ctx2 = ctx.clone();
        open_btn.connect_clicked(move |b| {
            if let Some(t) = b.tooltip_text() {
                widgets::open_path(&ctx2, std::path::Path::new(t.as_str()));
            }
        });
    }
    {
        let (ctx2, panel, details, dview, ar) = (
            ctx.clone(),
            panel.clone(),
            details.clone(),
            dview.clone(),
            ar.clone(),
        );
        verify_btn.connect_clicked(move |_| {
            let (panel, details, dview, ar) =
                (panel.clone(), details.clone(), dview.clone(), ar.clone());
            widgets::choose_file(
                &ctx2.window,
                "A rip's report (NAME.json)",
                REPORTS,
                move |p| {
                    panel.start("Verifying the rip…");
                    panel.busy("Decoding and checking every file");
                    let (panel, details, dview) = (panel.clone(), details.clone(), dview.clone());
                    let online = ar.is_active();
                    runner::background(
                        move || audio::verify(&p, online),
                        move |r| match r {
                            Ok((ok, text)) => {
                                panel.finish(
                                    End::of(ok),
                                    if ok {
                                        "Every file matches its rip report"
                                    } else {
                                        "Some files do not match their rip report"
                                    },
                                );
                                dview.buffer().set_text(&text);
                                details.set_visible(true);
                                details.set_expanded(true);
                            }
                            Err(e) => panel.finish(End::Stopped, &e),
                        },
                    );
                },
            );
        });
    }

    // Drives: from sysfs (nothing is opened until Read Disc).
    // DRIVESALVAGE_UI_AUDIO_DEVICE adds a drive and reads it at start (tests
    // and screenshots with a virtual drive).
    let env_dev = std::env::var_os("DRIVESALVAGE_UI_AUDIO_DEVICE").map(PathBuf::from);
    let load = {
        let (state, drive, refresh, read_disc, env_dev) = (
            state.clone(),
            drive.clone(),
            refresh.clone(),
            read_disc.clone(),
            env_dev.clone(),
        );
        move |read: bool| {
            let (state, drive, refresh, read_disc, env_dev) = (
                state.clone(),
                drive.clone(),
                refresh.clone(),
                read_disc.clone(),
                env_dev.clone(),
            );
            runner::background(disks::optical_drives, move |mut list| {
                if let Some(e) = &env_dev {
                    if !list.contains(e) {
                        list.insert(0, e.clone());
                    }
                }
                if state.borrow().drives != list {
                    let labels: Vec<String> =
                        list.iter().map(|p| p.display().to_string()).collect();
                    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                    drive.set_model(Some(&gtk::StringList::new(&refs)));
                    let pos = env_dev
                        .as_ref()
                        .and_then(|e| list.iter().position(|p| p == e))
                        .unwrap_or(0);
                    drive.set_selected(pos as u32);
                    drive.set_subtitle(if list.is_empty() {
                        "No optical drive found"
                    } else {
                        ""
                    });
                    state.borrow_mut().drives = list;
                }
                refresh();
                if read {
                    read_disc();
                }
            });
        }
    };
    let load = Rc::new(load);
    load(env_dev.is_some());

    let mut p = Page::new(
        "audio",
        "Audio CD",
        "media-optical-cd-audio-symbolic",
        scroll,
    );
    p.start = Some(Box::new(move || rip()));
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
    p.refresh = Some(Box::new(move || load(false)));
    p
}
