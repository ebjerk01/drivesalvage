// SPDX-License-Identifier: GPL-3.0-or-later
//! Audio CD glue: [`crate::audio::Audio`] to `AudioState`, the disc reads,
//! the MusicBrainz lookup and the rip on worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_appcore::audio::MODES;
use drivesalvage_appcore::Update;
use slint::{ComponentHandle, ModelRc, VecModel};

use super::{background, open_path, ss, stats, tone};
use crate::app::{cell_state, legend, update_model, App};
use crate::audio::{Audio, Phase};
use crate::backup::Tone;
use crate::mapview::MapView;
use crate::ui::{AppWindow, AudioState, CellState, PagePhase, TrackRow};

/// The page's dialog: stop the rip?
pub const ASK_STOP: u32 = 1;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Audio>,
    tracks: Rc<VecModel<TrackRow>>,
    cells: Rc<VecModel<CellState>>,
    map: RefCell<MapView>,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    loading: Cell<bool>,
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    {
        let s = app.settings.borrow();
        *app.pages.audio.state.borrow_mut() = Audio::new(s.audio_flac, s.audio_folder.clone());
    }
    let s = ui.global::<AudioState>();
    s.set_tracks(ModelRc::from(app.pages.audio.tracks.clone()));
    s.set_map_cells(ModelRc::from(app.pages.audio.cells.clone()));
    let on = |f: fn(&App)| {
        let w = Rc::downgrade(app);
        move || {
            if let Some(app) = w.upgrade() {
                f(&app)
            }
        }
    };
    let w = Rc::downgrade(app);
    s.on_select_drive(move |i| {
        if let Some(app) = w.upgrade() {
            let n = app.pages.audio.state.borrow_mut().select(i.max(0) as usize);
            if let Some(n) = n {
                read(&app, n);
            }
            render(&app);
        }
    });
    s.on_read_disc(on(again));
    let w = Rc::downgrade(app);
    s.on_set_mode(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages.audio.state.borrow_mut().mode = (i.max(0) as usize).min(MODES.len() - 1);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_use_db(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.audio.state.borrow_mut().use_db = v;
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_manual(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.audio.state.borrow_mut().set_manual(v);
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_format(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages.audio.state.borrow_mut().flac = i == 0;
            app.settings.borrow_mut().audio_flac = i == 0;
            app.save_settings();
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_accuraterip(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.audio.state.borrow_mut().accuraterip = v;
            render(&app);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_musicbrainz(move |v| {
        if let Some(app) = w.upgrade() {
            app.pages.audio.state.borrow_mut().musicbrainz = v;
            if v {
                names(&app);
            }
            render(&app);
        }
    });
    s.on_lookup_names(on(names));
    let w = Rc::downgrade(app);
    s.on_choose_release(move |i| {
        if let Some(app) = w.upgrade() {
            // 0 is "keep the CD-TEXT names" in the chooser.
            if i > 0 {
                choose_release(&app, (i - 1) as usize);
            }
        }
    });
    s.on_choose_folder(on(|app| {
        app.pick_folder("Choose the folder for audio rips", |app, p| {
            set_folder(app, p)
        })
    }));
    let w = Rc::downgrade(app);
    s.on_set_name(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.audio.state.borrow_mut().set_name(&t);
            render(&app);
        }
    });
    s.on_start(on(start));
    s.on_stop(on(ask_stop));
    let w = Rc::downgrade(app);
    s.on_select_track(move |i| {
        if let Some(app) = w.upgrade() {
            app.pages.audio.state.borrow_mut().track = i.max(0) as usize;
        }
    });
    s.on_open_folder(on(|app| {
        let dir = app
            .pages
            .audio
            .state
            .borrow()
            .ripped
            .as_ref()
            .map(|r| r.dir.clone());
        if let Some(d) = dir {
            open_path(app, &d);
        }
    }));
    s.on_verify(on(verify));
    s.on_verify_earlier(on(verify_earlier));
    let w = Rc::downgrade(app);
    s.on_map_geometry(move |c, r| {
        if let Some(app) = w.upgrade() {
            if app.pages.audio.map.borrow_mut().set_geometry(c, r) {
                render_map(&app);
            }
        }
    });
    let w = Rc::downgrade(app);
    s.on_map_describe(move |i| {
        w.upgrade()
            .and_then(|app| {
                let m = app.pages.audio.state.borrow().map()?;
                Some(ss(app
                    .pages
                    .audio
                    .map
                    .borrow()
                    .describe(&m, i.max(0) as usize)))
            })
            .unwrap_or_default()
    });
    let w = Rc::downgrade(app);
    s.on_map_zoom_in(move |i| {
        if let Some(app) = w.upgrade() {
            let m = app.pages.audio.state.borrow().map();
            if m.is_some_and(|m| {
                app.pages
                    .audio
                    .map
                    .borrow_mut()
                    .zoom_in(&m, i.max(0) as usize)
            }) {
                render_map(&app);
            }
        }
    });
    s.on_map_zoom_out(on(|app| {
        let m = app.pages.audio.state.borrow().map();
        if m.is_some_and(|m| app.pages.audio.map.borrow_mut().zoom_out(&m)) {
            render_map(app);
        }
    }));
    s.on_map_zoom_reset(on(|app| {
        if app.pages.audio.map.borrow_mut().reset() {
            render_map(app);
        }
    }));
    render(app);
}

/// The folder rips go to (also kept in the settings).
pub fn set_folder(app: &App, p: PathBuf) {
    app.pages.audio.state.borrow_mut().folder = Some(p.clone());
    app.settings.borrow_mut().audio_folder = Some(p);
    app.save_settings();
    render(app);
}

/// List the drives (sysfs only); reads the disc of a newly chosen drive.
pub fn load(app: &App) {
    if app.pages.audio.loading.replace(true) {
        return;
    }
    let b = app.backend.clone();
    background(
        app,
        "audio drives",
        move || b.devices(),
        |app, list| {
            app.pages.audio.loading.set(false);
            let n = app.pages.audio.state.borrow_mut().set_drives(list);
            if let Some(n) = n {
                read(app, n);
            }
            render(app);
        },
    );
}

/// Read the disc again (F5, "Read disc").
pub fn again(app: &App) {
    let n = app.pages.audio.state.borrow_mut().again();
    match n {
        Some(n) => read(app, n),
        None if !app.pages.audio.state.borrow().busy() => load(app),
        None => {}
    }
    render(app);
}

fn read(app: &App, node: PathBuf) {
    let b = app.backend.clone();
    let n = node.clone();
    background(
        app,
        "audio info",
        move || b.audio_info(&n),
        move |app, r| {
            if app.pages.audio.state.borrow_mut().set_disc(&node, r) {
                reset_map(app);
                names(app);
            }
            render(app);
        },
    );
}

/// Choose one of several MusicBrainz matches (from 0): its names.
pub fn choose_release(app: &App, i: usize) {
    let Some((node, n)) = app.pages.audio.state.borrow_mut().ask_release(i) else {
        return;
    };
    let b = app.backend.clone();
    let dev = node.clone();
    background(
        app,
        "musicbrainz",
        move || b.audio_names(&dev, Some(&n)),
        move |app, r| {
            app.pages.audio.state.borrow_mut().set_names(&node, r);
            render(app);
        },
    );
    render(app);
}

/// Ask MusicBrainz (only when the user turned it on).
fn names(app: &App) {
    let Some(node) = app.pages.audio.state.borrow_mut().ask_names() else {
        return;
    };
    let b = app.backend.clone();
    let n = node.clone();
    background(
        app,
        "musicbrainz",
        move || b.audio_names(&n, None),
        move |app, r| {
            app.pages.audio.state.borrow_mut().set_names(&node, r);
            render(app);
        },
    );
}

/// Ctrl+Return or Start rip.
pub fn start(app: &App) {
    // The backup page's job may be reading the same drive.
    let device = app
        .pages
        .audio
        .state
        .borrow()
        .device()
        .map(|d| d.node.clone());
    {
        let b = app.backup.borrow();
        let busy = matches!(
            b.phase,
            crate::backup::Phase::Running | crate::backup::Phase::Cancelling
        );
        if busy && b.selected_drive().map(|d| &d.device) == device.as_ref() {
            drop(b);
            app.error_dialog(
                "The drive is busy",
                "A disc backup is reading this drive. Wait for it to finish, or stop it on the Disc backup page.",
            );
            return;
        }
    }
    let Some((o, d)) = app.pages.audio.state.borrow_mut().start() else {
        render(app);
        return;
    };
    reset_map(app);
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.audio.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    let mail = app.mail.clone();
    let spawned = std::thread::Builder::new()
        .name("audio rip".into())
        .spawn(move || {
            let mut last = Instant::now() - Duration::from_secs(1);
            let mut frac: Option<(Option<f64>, String)> = None;
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                b.audio_rip(&o, &d, &stop, &mut |u| match u {
                    Update::Fraction(f, s) => frac = Some((f, s)),
                    Update::Audio(l) => {
                        // At most ~12 updates a second reach the window.
                        if last.elapsed() < Duration::from_millis(80) {
                            return;
                        }
                        last = Instant::now();
                        let f = frac.clone();
                        mail.post(move |app| {
                            let mut st = app.pages.audio.state.borrow_mut();
                            if let Some((f, s)) = f {
                                st.set_progress(f, &s);
                            }
                            st.set_live(*l);
                            drop(st);
                            render(app);
                        });
                    }
                    _ => {}
                })
            }))
            .unwrap_or_else(|_| Err("The rip stopped on an internal error".into()));
            mail.post(move |app| {
                app.pages.audio.stop.borrow_mut().take();
                app.pages.audio.state.borrow_mut().finish(r);
                render(app);
            });
        });
    if let Err(e) = spawned {
        app.pages
            .audio
            .state
            .borrow_mut()
            .finish(Err(format!("Cannot start the rip: {e}")));
    }
    render(app);
}

/// Ctrl+. or Stop rip: ask first.
pub fn ask_stop(app: &App) {
    if app.pages.audio.state.borrow().phase != Phase::Ripping {
        return;
    }
    super::ask(
        app,
        ASK_STOP,
        "Stop the rip?",
        "A stopped rip keeps nothing: the tracks read so far are removed. Rip the disc again later to get it.",
        "Stop rip",
        true,
    );
}

/// The answer to [`ask_stop`].
pub fn stop(app: &App) {
    if app.pages.audio.state.borrow_mut().stop() {
        if let Some(s) = app.pages.audio.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

fn verify(app: &App) {
    let Some(r) = app.pages.audio.state.borrow().report() else {
        return;
    };
    verify_report(app, r);
}

/// "Verify a rip…": choose an earlier rip's report (`NAME.json`).
fn verify_earlier(app: &App) {
    let start = app.pages.audio.state.borrow().folder.clone();
    super::kit_b::choose(
        app,
        super::kit_b::Pick::File,
        "A rip's report (NAME.json)",
        start,
        |app, p| verify_report(app, p[0].clone()),
    );
}

/// Recompute the checksums of the rip with report `report` (`NAME.json`,
/// this rip's or an earlier one) and compare them with the report.
pub fn verify_report(app: &App, report: std::path::PathBuf) {
    let ar = {
        let mut st = app.pages.audio.state.borrow_mut();
        if st.verifying || st.busy() {
            return;
        }
        st.verifying = true;
        st.verified = None;
        st.accuraterip
    };
    let b = app.backend.clone();
    background(
        app,
        "audio verify",
        move || b.audio_verify(&report, ar),
        |app, r| {
            app.pages.audio.state.borrow_mut().set_verified(r);
            render(app);
        },
    );
    render(app);
}

/// A new disc or rip: the whole map, no zoom.
fn reset_map(app: &App) {
    let mut v = app.pages.audio.map.borrow_mut();
    let (cols, rows) = (v.cols, v.rows);
    *v = MapView {
        cols,
        rows,
        ..MapView::default()
    };
}

fn render_map(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<AudioState>();
    let m = app.pages.audio.state.borrow().map();
    s.set_has_map(m.is_some());
    let Some(m) = m else {
        update_model(&app.pages.audio.cells, Vec::new());
        return;
    };
    let mut v = app.pages.audio.map.borrow_mut();
    if v.capacity() == 0 {
        // Not shown yet: a grid until the component reports its size.
        v.set_geometry(64, 16);
    }
    v.render(&m);
    let cells: Vec<CellState> = v.cells.iter().map(|c| cell_state(*c)).collect();
    update_model(&app.pages.audio.cells, cells);
    s.set_map_reading(
        m.position
            .and_then(|p| v.cell_of(p))
            .map_or(-1, |i| i as i32),
    );
    s.set_map_scale(ss(v.scale_text(&m)));
    s.set_map_legend(legend(&m));
    s.set_map_summary(ss(m.summary()));
    s.set_map_live(m.position.is_some());
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<AudioState>();
    let st = app.pages.audio.state.borrow();
    s.set_drives(ModelRc::new(VecModel::from(
        st.drives
            .iter()
            .map(|d| ss(format!("{} · {}", d.title(), d.node.display())))
            .collect::<Vec<_>>(),
    )));
    s.set_drive(st.current().map_or(-1, |i| i as i32));
    s.set_reading(st.reading);
    s.set_has_disc(st.disc.is_some());
    let (album, artist) = st.album();
    s.set_album(ss(album));
    s.set_artist(ss(artist));
    s.set_disc_stats(stats(st.disc_stats()));
    s.set_names_text(ss(st.names_text()));
    s.set_phase(match st.phase {
        Phase::Idle => PagePhase::Idle,
        Phase::Ripping => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Problems => PagePhase::Problems,
        Phase::Failed => PagePhase::Failed,
    });
    s.set_busy(st.busy());
    let (w, wt) = st.word();
    s.set_word(ss(w));
    s.set_word_tone(tone(wt));
    let (h, ht) = st.headline();
    s.set_headline(ss(h));
    s.set_headline_tone(tone(crate::status::line_tone(st.status(), ht)));
    s.set_fraction(st.fraction.map_or(-1.0, |f| f as f32));
    s.set_rip_stats(stats(st.rip_stats()));
    s.set_options_enabled(!st.busy());
    s.set_mode(st.mode as i32);
    s.set_mode_text(ss(MODES[st.mode.min(MODES.len() - 1)].2));
    s.set_has_db(st.has_db_offset());
    s.set_use_db(st.use_db && st.has_db_offset());
    s.set_manual(st.manual);
    s.set_offset_text(ss(st.offset_text()));
    s.set_format(if st.flac { 0 } else { 1 });
    s.set_accuraterip(st.accuraterip);
    s.set_musicbrainz(st.musicbrainz);
    let mut c = vec![ss("Choose a release…")];
    c.extend(st.candidates.iter().map(ss));
    s.set_candidates(ModelRc::new(VecModel::from(c)));
    s.set_release(st.release.map_or(0, |i| i as i32 + 1));
    s.set_naming(st.naming);
    s.set_folder(ss(st
        .folder
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    if s.get_name().as_str() != st.name {
        s.set_name(ss(&st.name));
    }
    let blocker = st.blocker();
    s.set_can_start(blocker.is_none());
    s.set_start_hint(ss(blocker.unwrap_or_default()));
    let rows: Vec<TrackRow> = st
        .rows()
        .iter()
        .enumerate()
        .map(|(i, r)| TrackRow {
            index: i as i32,
            number: ss(format!("{:02}", r.number)),
            title: ss(&r.title),
            line2: ss(r.line2()),
            length: ss(&r.length),
            badge: ss(r.badge()),
            tone: tone(r.tone),
            progress: r.progress,
            crc: ss(&r.crc),
            audio: r.audio,
        })
        .collect();
    let n = rows.len();
    s.set_track(if n == 0 {
        -1
    } else {
        st.track.min(n - 1) as i32
    });
    s.set_has_result(st.ripped.is_some());
    s.set_suspicious(ModelRc::new(VecModel::from(
        st.suspicious().into_iter().map(ss).collect::<Vec<_>>(),
    )));
    s.set_can_verify(st.report().is_some());
    s.set_verifying(st.verifying);
    match &st.verified {
        Some((ok, t)) => {
            s.set_verified(ss(t));
            s.set_verified_tone(tone(if *ok { Tone::Good } else { Tone::Warn }));
        }
        None => s.set_verified(ss("")),
    }
    drop(st);
    update_model(&app.pages.audio.tracks, rows);
    render_map(app);
}
