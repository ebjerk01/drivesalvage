// SPDX-License-Identifier: GPL-3.0-or-later
//! Tape capture: copy MiniDV, Digital8 and HDV tapes from a camcorder over
//! FireWire (docs/DV-CAPTURE.md). The page shows whether a camera is there
//! and what to do when it is not, the tape's state and transport buttons,
//! and captures into a new project folder with a scene list that fills in
//! as the tape plays; then recovers damaged frames and makes MP4 copies.
//! Every camera command is a `dv` command of the CLI library
//! (`drivesalvage_ui::tape`), run on a worker thread; nothing records.
//!
//! Provenance: original code over [`crate::tape`] and GTK4/libadwaita.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use adw::prelude::*;
use drivesalvage_ui::tape::{
    self, Camera, CaptureSettings, Live, LiveScenes, Outcome, Project, SceneRow, Source, Split,
    Tone, Transport,
};
use drivesalvage_ui::{human, Update};
use gtk::glib;

use super::Page;
use crate::app::{self, Ctx};
use crate::runner;
use crate::widgets::{self, End, JobPanel};

/// Whether this build knows the `dv` commands (`drivesalvage dv ...`).
pub fn available() -> bool {
    drivesalvage::api::run(&["dv".to_string(), "--help".to_string()]).code == 0
}

/// Scene rows shown at most (the project has them all).
const MAX_ROWS: usize = 500;
/// How often the tape's state is asked while the page is idle and shown.
const POLL_S: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Capture,
    Recover,
    Convert,
}

type Then = Box<dyn FnOnce(&Rc<Ui>)>;
type Work = dyn FnOnce(
        &AtomicBool,
        &mut dyn FnMut(Update),
        &mut dyn FnMut(Live),
    ) -> drivesalvage_ui::Result<Outcome>
    + Send;

#[derive(Default)]
struct State {
    src: Source,
    camera: Option<Camera>,
    project: Option<Project>,
    job: Option<runner::Job>,
    kind: Option<Kind>,
    /// Counts jobs, so late progress of an ended job is ignored.
    generation: u32,
    /// A list, status or transport command is running.
    asking: bool,
    parent: PathBuf,
    /// The folder of the running capture.
    capture_dir: Option<PathBuf>,
    started: Option<Instant>,
    live: LiveScenes,
}

/// A number with a caption, for the live counters.
struct Stat {
    root: gtk::Box,
    value: gtk::Label,
    caption: gtk::Label,
}

impl Stat {
    fn new(caption: &str) -> Stat {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 2);
        root.set_margin_end(28);
        let value = gtk::Label::builder()
            .label("–")
            .xalign(0.0)
            .css_classes(["title-2", "numeric"])
            .build();
        let caption = gtk::Label::builder()
            .label(caption)
            .xalign(0.0)
            .css_classes(["dim-label", "caption"])
            .build();
        root.append(&value);
        root.append(&caption);
        Stat {
            root,
            value,
            caption,
        }
    }

    fn set(&self, v: &str) {
        self.value.set_text(v);
    }
}

struct Ui {
    ctx: Ctx,
    root: gtk::ScrolledWindow,
    st: RefCell<State>,
    cam_icon: gtk::Image,
    cam_row: adw::ActionRow,
    details: adw::ExpanderRow,
    details_label: gtk::Label,
    fix: gtk::Box,
    fix_label: gtk::Label,
    tape_row: adw::ActionRow,
    transport: Vec<(Transport, gtk::Button)>,
    name: adw::EntryRow,
    folder_row: adw::ActionRow,
    from: adw::ComboRow,
    blank: adw::SpinRow,
    split: adw::ComboRow,
    manual: adw::SwitchRow,
    avi: adw::SwitchRow,
    capture_btn: gtk::Button,
    open_btn: gtk::Button,
    folder_btn: gtk::Button,
    panel: Rc<JobPanel>,
    stats: gtk::FlowBox,
    s_tc: Stat,
    s_scenes: Stat,
    s_frames: Stat,
    s_damaged: Stat,
    s_elapsed: Stat,
    scenes: adw::PreferencesGroup,
    scene_rows: RefCell<Vec<adw::ActionRow>>,
    after: adw::PreferencesGroup,
    passes: adw::SpinRow,
    recover_row: adw::ActionRow,
    recover_btn: gtk::Button,
    mp4_row: adw::ActionRow,
    mp4_btn: gtk::Button,
    mp4_open: gtk::Button,
}

fn ended(t: Tone) -> End {
    match t {
        Tone::Clean => End::Clean,
        Tone::Damaged => End::Damaged,
        Tone::Stopped => End::Stopped,
    }
}

fn row_button(text: &str, class: Option<&str>) -> gtk::Button {
    let b = widgets::button(text, class);
    b.set_valign(gtk::Align::Center);
    b
}

fn capitalised(s: &str) -> String {
    let mut s = s.to_owned();
    if let Some(f) = s.get_mut(0..1) {
        f.make_ascii_uppercase();
    }
    s
}

impl Ui {
    fn idle(&self) -> bool {
        self.st.borrow().job.is_none()
    }

    fn found(&self) -> bool {
        matches!(self.st.borrow().camera, Some(Camera::Found(_)))
    }

    /// The project folder the name and folder rows describe.
    fn target(&self) -> Result<PathBuf, String> {
        let parent = self.st.borrow().parent.clone();
        tape::project_dir(&parent, &self.name.text())
    }

    /// Buttons and rows that depend on the state.
    fn sync(&self) {
        let idle = self.idle();
        let found = self.found();
        let target = self.target();
        let asking = self.st.borrow().asking;
        for (_, b) in &self.transport {
            b.set_sensitive(idle && found && !asking);
        }
        self.folder_row.set_subtitle(&match &target {
            Ok(p) => format!("Creates {}", p.display()),
            Err(e) => e.clone(),
        });
        if target.is_err() {
            self.name.add_css_class("error");
        } else {
            self.name.remove_css_class("error");
        }
        self.capture_btn
            .set_sensitive(idle && found && target.is_ok());
        self.capture_btn.set_tooltip_text(Some(if found {
            "Ctrl+Return"
        } else {
            "Connect a camera first (see above)"
        }));
        self.from.set_sensitive(!self.manual.is_active());
        self.open_btn.set_sensitive(idle);
        let st = self.st.borrow();
        let project = st.project.as_ref();
        self.folder_btn
            .set_visible(project.is_some_and(|p| p.dir.is_dir()));
        self.after.set_visible(project.is_some());
        if let Some(p) = project {
            let can_recover = p.damaged > 0 && found;
            self.recover_btn.set_sensitive(idle && can_recover);
            self.passes.set_sensitive(idle && can_recover);
            self.recover_row.set_subtitle(&if p.damaged == 0 {
                "No damaged frames: nothing to recover".to_owned()
            } else if !found {
                format!(
                    "{} damaged frames. Connect the camera with this tape to read them again.",
                    p.damaged
                )
            } else {
                format!(
                    "{} damaged frames. Plays each damaged stretch again and keeps the best copy of \
                     every frame; frames only get better.",
                    p.damaged
                )
            });
            let ff = tape::ffmpeg_installed();
            self.mp4_btn
                .set_sensitive(idle && ff && !p.scenes.is_empty());
            let n = p.mp4_count();
            self.mp4_row.set_subtitle(&if !ff {
                tape::FFMPEG_MISSING.to_owned()
            } else if n > 0 {
                format!(
                    "{n} MP4 cop{} in the mp4 folder: they play on phones, TVs and in any player",
                    if n == 1 { "y" } else { "ies" }
                )
            } else {
                "An MP4 file per scene in the mp4 folder, for phones, TVs and sharing. The .dv files \
                 stay the archive."
                    .to_owned()
            });
            self.mp4_open.set_visible(n > 0);
        }
    }

    fn show_camera(&self, c: &Camera) {
        let (title, sub) = tape::camera_text(c);
        self.cam_row.set_title(&title);
        self.cam_row.set_subtitle(&sub);
        let (icon, ok) = match c {
            Camera::Found(_) => ("camera-video-symbolic", true),
            Camera::NoPermission { .. } => ("dialog-password-symbolic", false),
            _ => ("dialog-warning-symbolic", false),
        };
        self.cam_icon.set_icon_name(Some(icon));
        if ok {
            self.cam_icon.remove_css_class("warning");
            self.cam_icon.add_css_class("success");
        } else {
            self.cam_icon.remove_css_class("success");
            self.cam_icon.add_css_class("warning");
        }
        let hints = match c {
            Camera::NoController { hints }
            | Camera::NoCamera { hints }
            | Camera::NoPermission { hints, .. } => hints.join("\n\n"),
            Camera::Found(f) if !f.subunits.is_empty() => {
                format!("Parts the camera reports: {}", f.subunits.join(", "))
            }
            _ => String::new(),
        };
        self.details_label.set_text(&hints);
        self.details.set_visible(!hints.is_empty());
        match c {
            Camera::NoPermission { udev_rule, .. } => {
                self.fix_label.set_text(&tape::permission_fix(udev_rule));
                self.fix.set_visible(true);
            }
            _ => self.fix.set_visible(false),
        }
        self.tape_row.set_visible(ok);
        if ok {
            self.tape_row.set_subtitle("Asking the camera…");
        }
        self.st.borrow_mut().camera = Some(c.clone());
        self.sync();
    }

    /// Ask `dv list` again (F5, Refresh, page shown), then `then`.
    fn refresh(self: &Rc<Self>, then: Option<Then>) {
        {
            let mut st = self.st.borrow_mut();
            if st.asking || st.job.is_some() {
                return;
            }
            st.asking = true;
        }
        self.cam_row.set_subtitle("Looking for a camera…");
        let src = self.st.borrow().src.clone();
        let ui = self.clone();
        runner::background(
            move || {
                let c = tape::list(&src);
                let status = match &c {
                    Camera::Found(f) => {
                        let mut s = src.clone();
                        if s.sim.is_none() {
                            s.device = Some(f.path.clone());
                        }
                        Some(tape::status(&s))
                    }
                    _ => None,
                };
                (c, status)
            },
            move |(c, status)| {
                {
                    let mut st = ui.st.borrow_mut();
                    st.asking = false;
                    // Several cameras: the first is used from now on.
                    if st.src.sim.is_none() {
                        st.src.device = match &c {
                            Camera::Found(f) => Some(f.path.clone()),
                            _ => None,
                        };
                    }
                }
                ui.show_camera(&c);
                if let Some(s) = status {
                    ui.show_status(s);
                }
                if let Some(f) = then {
                    f(&ui);
                }
            },
        );
    }

    fn show_status(&self, s: drivesalvage_ui::Result<tape::TapeStatus>) {
        self.tape_row.set_subtitle(&match s {
            Ok(t) => tape::status_line(&t),
            Err(e) => format!("The camera does not answer: {}", human::error(&e)),
        });
    }

    /// Ask `dv status` when idle and shown.
    fn poll(self: &Rc<Self>) {
        if !self.root.is_mapped() || !self.found() {
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            if st.asking || st.job.is_some() {
                return;
            }
            st.asking = true;
        }
        let src = self.st.borrow().src.clone();
        let ui = self.clone();
        runner::background(
            move || tape::status(&src),
            move |s| {
                ui.st.borrow_mut().asking = false;
                if ui.idle() {
                    ui.show_status(s);
                }
            },
        );
    }

    fn press(self: &Rc<Self>, t: Transport) {
        {
            let mut st = self.st.borrow_mut();
            if st.asking || st.job.is_some() {
                return;
            }
            st.asking = true;
        }
        self.sync();
        self.tape_row.set_subtitle(&format!("{}…", t.label()));
        let src = self.st.borrow().src.clone();
        let ui = self.clone();
        runner::background(
            move || {
                let r = tape::control(t, &src);
                (r, tape::status(&src))
            },
            move |(r, s)| {
                ui.st.borrow_mut().asking = false;
                ui.show_status(s);
                if let Err(e) = r {
                    app::show_error(&ui.ctx.window, &format!("{} did not work", t.label()), &e);
                }
                ui.sync();
            },
        );
    }

    fn clear_scenes(&self) {
        for r in self.scene_rows.borrow_mut().drain(..) {
            self.scenes.remove(&r);
        }
    }

    fn scene_row(&self, r: &SceneRow, dir: Option<&Path>) -> adw::ActionRow {
        let a = adw::ActionRow::builder()
            .use_markup(false)
            .title(tape::scene_title(r))
            .subtitle(tape::scene_subtitle(r))
            .build();
        let img = gtk::Image::from_icon_name(if r.open {
            "media-record-symbolic"
        } else if r.damaged > 0 {
            "dialog-warning-symbolic"
        } else {
            "object-select-symbolic"
        });
        if r.damaged > 0 {
            img.add_css_class("warning");
        } else if r.open {
            img.add_css_class("error");
        } else {
            img.add_css_class("success");
        }
        a.add_prefix(&img);
        if let Some(d) = dir.filter(|_| !r.open) {
            let file = d.join(&r.file);
            let b = widgets::icon_button("media-playback-start-symbolic", "Play this scene");
            let ctx = self.ctx.clone();
            b.connect_clicked(move |_| widgets::open_path(&ctx, &file));
            a.add_suffix(&b);
        }
        a
    }

    fn show_scenes(&self, rows: &[SceneRow], dir: Option<&Path>, summary: Option<String>) {
        self.clear_scenes();
        for r in rows.iter().take(MAX_ROWS) {
            let a = self.scene_row(r, dir);
            self.scenes.add(&a);
            self.scene_rows.borrow_mut().push(a);
        }
        self.scenes.set_title(&format!(
            "{} scene{}",
            rows.len(),
            if rows.len() == 1 { "" } else { "s" }
        ));
        let mut desc = summary.unwrap_or_default();
        if rows.len() > MAX_ROWS {
            desc.push_str(" · only the first scenes are listed; the folder has them all");
        }
        self.scenes
            .set_description((!desc.is_empty()).then_some(desc.as_str()));
        self.scenes.set_visible(!rows.is_empty());
    }

    fn show_project(&self, p: Option<Project>) {
        if let Some(p) = &p {
            self.show_scenes(&p.scenes, Some(&p.dir), Some(tape::project_summary(p)));
            self.after
                .set_description(Some(&p.dir.display().to_string()));
        }
        self.st.borrow_mut().project = p;
        self.sync();
    }

    /// Show a project captured earlier (`fresh`: opened by the user, so
    /// the last job's result is hidden).
    fn open_project(self: &Rc<Self>, dir: PathBuf, fresh: bool) {
        let ui = self.clone();
        runner::background(
            move || tape::open_project(&dir),
            move |r| match r {
                Ok(p) => {
                    if fresh {
                        ui.panel.root.set_visible(false);
                        ui.stats.set_visible(false);
                    }
                    ui.show_project(Some(p));
                }
                Err(e) => app::show_error(&ui.ctx.window, "Not a tape project", &e),
            },
        );
    }

    fn on_live(&self, l: Live) {
        let kind = self.st.borrow().kind;
        match l {
            Live::Status(m) | Live::Warning(m) => self.panel.step(&capitalised(&m)),
            Live::Scene { n, file, date } => {
                let dir = self.st.borrow().capture_dir.clone();
                let rows = {
                    let mut st = self.st.borrow_mut();
                    st.live.scene(n, &file, date);
                    st.live.rows.clone()
                };
                self.s_scenes.set(&rows.len().to_string());
                self.scenes.set_title(&format!(
                    "{} scene{} so far",
                    rows.len(),
                    if rows.len() == 1 { "" } else { "s" }
                ));
                self.scenes.set_description(None);
                self.scenes.set_visible(true);
                if rows.len() > MAX_ROWS {
                    return;
                }
                // The previous scene is closed now: redraw it, add the new one.
                if let Some(prev) = rows.len().checked_sub(2).map(|i| &rows[i]) {
                    if let Some(old) = self.scene_rows.borrow_mut().pop() {
                        self.scenes.remove(&old);
                    }
                    let a = self.scene_row(prev, dir.as_deref());
                    self.scenes.add(&a);
                    self.scene_rows.borrow_mut().push(a);
                }
                if let Some(last) = rows.last() {
                    let a = self.scene_row(last, None);
                    self.scenes.add(&a);
                    self.scene_rows.borrow_mut().push(a);
                }
            }
            Live::Progress(p) => {
                // Blank tape has no time code: keep the last one.
                if let Some(tc) = &p.timecode {
                    self.s_tc.set(tc);
                }
                self.s_frames.set(&p.frames.to_string());
                self.s_damaged.set(&p.damaged.to_string());
                if kind == Some(Kind::Recover) {
                    self.s_scenes.set(&p.scene.to_string());
                    self.panel.busy(&format!(
                        "Reading scene {} again · {} damaged frames left",
                        p.scene, p.damaged
                    ));
                    return;
                }
                let (last, n) = {
                    let mut st = self.st.borrow_mut();
                    st.live.progress(&p);
                    (st.live.rows.last().cloned(), st.live.rows.len())
                };
                if let (Some(r), Some(a), true) =
                    (last, self.scene_rows.borrow().last(), n <= MAX_ROWS)
                {
                    a.set_subtitle(&tape::scene_subtitle(&r));
                }
                self.panel.busy(&format!(
                    "Capturing · {} of tape",
                    human::duration(p.seconds)
                ));
                self.panel.step(&match &p.date {
                    Some(d) => format!("Playing a recording made {d}"),
                    None if p.timecode.is_none() => "Blank tape…".to_owned(),
                    None => "Playing (no recording date on this stretch)".to_owned(),
                });
            }
            Live::Convert {
                job,
                jobs,
                file,
                done,
                total,
            } => {
                let f = tape::convert_fraction(job, jobs, done, total);
                let name = Path::new(&file)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or(file);
                self.panel
                    .fraction(f, &format!("Scene {job} of {jobs}: {name}"));
            }
        }
    }

    fn tick(&self) {
        if let Some(t) = self.st.borrow().started {
            self.s_elapsed
                .set(&human::duration(t.elapsed().as_secs_f64()));
        }
    }

    /// Start a job of `kind`; `work` gets the stop flag and the update and
    /// live callbacks.
    fn launch(self: &Rc<Self>, kind: Kind, title: &str, work: Box<Work>) {
        let generation = {
            let mut st = self.st.borrow_mut();
            if st.job.is_some() {
                return;
            }
            st.generation += 1;
            st.kind = Some(kind);
            st.started = Some(Instant::now());
            st.live = LiveScenes::default();
            st.generation
        };
        self.panel.start(match kind {
            Kind::Capture => "Starting the camera…",
            Kind::Recover => "Recovering…",
            Kind::Convert => "Making MP4 copies…",
        });
        let captions = match kind {
            Kind::Recover => ["Scene", "Frames repaired", "Damaged frames left"],
            _ => ["Scenes", "Frames", "Damaged frames"],
        };
        self.s_scenes.caption.set_text(captions[0]);
        self.s_frames.caption.set_text(captions[1]);
        self.s_damaged.caption.set_text(captions[2]);
        for s in [&self.s_tc, &self.s_scenes, &self.s_frames, &self.s_damaged] {
            s.set("–");
        }
        self.s_elapsed.set("0 s");
        self.stats.set_visible(kind != Kind::Convert);
        if kind == Kind::Capture {
            self.clear_scenes();
            self.scenes.set_visible(false);
        }
        let (tx, rx) = async_channel::unbounded::<Live>();
        {
            let ui = self.clone();
            glib::spawn_future_local(async move {
                while let Ok(l) = rx.recv().await {
                    let current = {
                        let st = ui.st.borrow();
                        st.generation == generation && st.job.is_some()
                    };
                    if current {
                        ui.on_live(l);
                    }
                }
            });
        }
        {
            let ui = self.clone();
            glib::timeout_add_seconds_local(1, move || {
                let running = {
                    let st = ui.st.borrow();
                    st.generation == generation && st.job.is_some()
                };
                if !running {
                    return glib::ControlFlow::Break;
                }
                ui.tick();
                glib::ControlFlow::Continue
            });
        }
        let (p1, ui) = (self.panel.clone(), self.clone());
        let job = runner::job(
            &self.ctx,
            title,
            move |stop, update| {
                let mut live = |l: Live| {
                    let _ = tx.send_blocking(l);
                };
                work(stop, update, &mut live)
            },
            move |u| {
                if let Update::Step(s) = u {
                    p1.step(&s);
                }
            },
            move |r: &drivesalvage_ui::Result<Outcome>| {
                ui.tick();
                let summary = match r {
                    Ok(o) => {
                        ui.panel.finish(ended(o.tone), &o.verdict);
                        ui.panel.step(&o.detail);
                        if let Some(p) = &o.project {
                            ui.s_scenes.caption.set_text("Scenes");
                            ui.s_scenes.set(&p.scenes.len().to_string());
                            if kind == Kind::Capture {
                                ui.s_frames.set(&p.frames.to_string());
                            }
                            ui.s_damaged.set(&p.damaged.to_string());
                            ui.show_project(Some(p.clone()));
                        }
                        o.verdict.clone()
                    }
                    Err(e) => {
                        let e = human::error(e);
                        ui.panel.finish(End::Stopped, &e);
                        // A capture that failed after some scenes still
                        // left a project worth showing.
                        let dir = ui.st.borrow().capture_dir.clone();
                        if let Some(d) = dir.filter(|d| d.join("project.json").is_file()) {
                            ui.open_project(d, false);
                        }
                        e
                    }
                };
                {
                    let mut st = ui.st.borrow_mut();
                    st.job = None;
                    st.kind = None;
                    st.capture_dir = None;
                }
                if kind == Kind::Capture {
                    let parent = ui.st.borrow().parent.clone();
                    ui.name.set_text(&tape::next_name(&parent));
                }
                ui.sync();
                summary
            },
        );
        self.st.borrow_mut().job = Some(job);
        self.sync();
    }

    fn capture(self: &Rc<Self>) {
        if !self.idle() || !self.found() {
            return;
        }
        let out = match self.target() {
            Ok(p) => p,
            Err(e) => {
                self.ctx.toast(&e);
                return;
            }
        };
        let mut o = CaptureSettings::new(out.clone());
        o.manual = self.manual.is_active();
        o.from_start = !o.manual && self.from.selected() == 0;
        o.max_blank_s = self.blank.value().round().max(1.0) as u32;
        o.split = Split::ALL[(self.split.selected() as usize).min(Split::ALL.len() - 1)];
        o.avi = self.avi.is_active();
        let manual = o.manual;
        let src = self.st.borrow().src.clone();
        {
            let mut st = self.st.borrow_mut();
            st.project = None;
            st.capture_dir = Some(out);
        }
        self.after.set_visible(false);
        self.folder_btn.set_visible(false);
        self.launch(
            Kind::Capture,
            "Tape capture",
            Box::new(move |stop, update, live| tape::run_capture(&o, &src, stop, update, live)),
        );
        if manual {
            self.panel.step(
                "Press PLAY on the camera now. Cancel stops the capture; what is captured is kept.",
            );
        }
    }

    fn recover(self: &Rc<Self>) {
        let Some(dir) = self.st.borrow().project.as_ref().map(|p| p.dir.clone()) else {
            return;
        };
        let passes = self.passes.value().round().max(1.0) as u32;
        let src = self.st.borrow().src.clone();
        self.launch(
            Kind::Recover,
            "Recover damaged frames",
            Box::new(move |stop, update, live| {
                tape::run_recover(&dir, passes, &src, stop, update, live)
            }),
        );
    }

    fn convert(self: &Rc<Self>) {
        let Some(dir) = self.st.borrow().project.as_ref().map(|p| p.dir.clone()) else {
            return;
        };
        self.launch(
            Kind::Convert,
            "Make MP4 copies",
            Box::new(move |stop, update, live| tape::run_convert(&dir, stop, update, live)),
        );
    }

    fn cancel(&self) {
        if let Some(j) = &self.st.borrow().job {
            j.cancel();
            self.panel.cancelling();
            self.panel
                .step("Stopping the tape; everything captured so far is kept…");
        }
    }
}

fn group_add(g: &adw::PreferencesGroup, rows: &[&gtk::Widget]) {
    for r in rows {
        g.add(*r);
    }
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    if !available() {
        body.append(
            &adw::StatusPage::builder()
                .icon_name("camera-video-symbolic")
                .title("Tape capture")
                .description(
                    "Capturing DV, Digital8 and HDV tapes over FireWire is not included in this build.",
                )
                .build(),
        );
        return Page::new("tape", "Tape capture", "camera-video-symbolic", scroll);
    }
    widgets::intro(
        &body,
        "Tape capture",
        "Copy MiniDV, Digital8 and HDV tapes from the camcorder over FireWire, exactly as they were \
         recorded: one file per scene, named by the date it was filmed. The tape is only played, wound \
         and stopped; nothing is ever recorded onto it.",
    );
    let src = Source::from_env();

    // Camera.
    let cam_group = adw::PreferencesGroup::builder().title("Camera").build();
    let cam_icon = gtk::Image::from_icon_name("camera-video-symbolic");
    cam_icon.set_pixel_size(32);
    let cam_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Looking for a camera…")
        .subtitle_lines(0)
        .build();
    cam_row.add_prefix(&cam_icon);
    let refresh_btn = widgets::icon_button("view-refresh-symbolic", "Look again (F5)");
    cam_row.add_suffix(&refresh_btn);
    let tape_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Tape")
        .subtitle_lines(2)
        .visible(false)
        .build();
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    buttons.add_css_class("linked");
    buttons.set_valign(gtk::Align::Center);
    let transport: Vec<(Transport, gtk::Button)> = Transport::ALL
        .iter()
        .map(|&t| {
            let b = gtk::Button::from_icon_name(t.icon());
            b.set_tooltip_text(Some(t.label()));
            b.update_property(&[gtk::accessible::Property::Label(t.label())]);
            buttons.append(&b);
            (t, b)
        })
        .collect();
    tape_row.add_suffix(&buttons);
    let details = adw::ExpanderRow::builder()
        .title("Details from the FireWire bus")
        .visible(false)
        .build();
    let details_label = widgets::label("", &["dim-label"]);
    details_label.set_margin_top(8);
    details_label.set_margin_bottom(8);
    details_label.set_margin_start(12);
    details_label.set_margin_end(12);
    details.add_row(
        &gtk::ListBoxRow::builder()
            .activatable(false)
            .child(&details_label)
            .build(),
    );
    group_add(
        &cam_group,
        &[
            cam_row.upcast_ref(),
            tape_row.upcast_ref(),
            details.upcast_ref(),
        ],
    );
    body.append(&cam_group);
    if let Some(p) = &src.sim {
        body.append(&widgets::label(
            &format!(
                "Simulated camcorder ({}={p}): the camera, its tape and its damage are made up; the \
                 files written are real.",
                tape::SIM_ENV
            ),
            &["dim-label", "caption"],
        ));
    }

    // What to run when this account may not use the camera.
    let fix = gtk::Box::new(gtk::Orientation::Vertical, 6);
    fix.append(&widgets::label(
        "Run these commands in a terminal (they ask for your password), then log out and in again:",
        &[],
    ));
    let fix_label = widgets::label("", &["monospace"]);
    fix_label.set_margin_top(8);
    fix_label.set_margin_bottom(8);
    fix_label.set_margin_start(10);
    fix_label.set_margin_end(10);
    let fix_frame = gtk::Frame::new(None);
    fix_frame.set_child(Some(&fix_label));
    fix.append(&fix_frame);
    let copy_btn = widgets::button("Co_py Commands", None);
    fix.append(&widgets::button_row(&[&copy_btn]));
    fix.set_visible(false);
    body.append(&fix);

    // Capture.
    let cap = adw::PreferencesGroup::builder()
        .title("Capture")
        .description("Each tape goes into a new folder; nothing is ever replaced.")
        .build();
    let parent = tape::default_parent();
    let name = adw::EntryRow::builder()
        .title("Tape name")
        .text(tape::next_name(&parent))
        .build();
    let folder_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Save in")
        .subtitle_lines(2)
        .build();
    let choose = row_button("C_hoose…", None);
    folder_row.add_suffix(&choose);
    let from = adw::ComboRow::builder()
        .title("Start")
        .use_subtitle(true)
        .model(&gtk::StringList::new(&[
            "From the beginning (rewinds first)",
            "From where the tape is now",
        ]))
        .build();
    let blank = adw::SpinRow::with_range(3.0, 120.0, 1.0);
    blank.set_title("Stop after this much blank tape");
    blank.set_subtitle("Seconds; a blank stretch this long means the recordings have ended");
    blank.set_value(10.0);
    let split_labels: Vec<&str> = Split::ALL.iter().map(|s| s.label()).collect();
    let split = adw::ComboRow::builder()
        .title("New scene")
        .use_subtitle(true)
        .model(&gtk::StringList::new(&split_labels))
        .build();
    let manual = adw::SwitchRow::builder()
        .title("Press PLAY on the camera myself")
        .subtitle(
            "For cameras that refuse remote control: the app sends no tape commands. Cancel stops \
             the capture.",
        )
        .build();
    let avi = adw::SwitchRow::builder()
        .title("Also save AVI files")
        .subtitle("For video editors that do not open .dv files; needs as much space again")
        .build();
    group_add(
        &cap,
        &[
            name.upcast_ref(),
            folder_row.upcast_ref(),
            from.upcast_ref(),
            blank.upcast_ref(),
            split.upcast_ref(),
            manual.upcast_ref(),
            avi.upcast_ref(),
        ],
    );
    body.append(&cap);

    let capture_btn = widgets::button("_Capture", Some("suggested-action"));
    let open_btn = widgets::button("_Open Project…", None);
    open_btn.set_tooltip_text(Some("Show a tape captured earlier"));
    let folder_btn = widgets::button("Open _Folder", None);
    folder_btn.set_visible(false);
    body.append(&widgets::button_row(&[
        &capture_btn,
        &open_btn,
        &folder_btn,
    ]));

    let panel = JobPanel::new();
    panel.cancel.set_tooltip_text(Some(
        "Stop the tape (Ctrl+.). Everything captured so far is kept.",
    ));
    body.append(&panel.root);
    let stats = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(5)
        .min_children_per_line(2)
        .row_spacing(8)
        .homogeneous(false)
        .halign(gtk::Align::Start)
        .build();
    let s_tc = Stat::new("Time code");
    let s_scenes = Stat::new("Scenes");
    let s_frames = Stat::new("Frames");
    let s_damaged = Stat::new("Damaged frames");
    let s_elapsed = Stat::new("Elapsed");
    for s in [&s_tc, &s_scenes, &s_frames, &s_damaged, &s_elapsed] {
        stats.insert(&s.root, -1);
        if let Some(c) = s.root.parent() {
            c.set_focusable(false);
        }
    }
    stats.set_visible(false);
    body.append(&stats);

    let scenes = adw::PreferencesGroup::builder()
        .title("Scenes")
        .visible(false)
        .build();
    body.append(&scenes);

    let after = adw::PreferencesGroup::builder()
        .title("Damaged frames and copies")
        .visible(false)
        .build();
    let recover_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Recover damaged frames")
        .subtitle_lines(0)
        .build();
    let recover_btn = row_button("_Recover", None);
    recover_row.add_suffix(&recover_btn);
    let passes = adw::SpinRow::with_range(1.0, 10.0, 1.0);
    passes.set_title("Recovery passes");
    passes.set_subtitle("How many times each damaged stretch is played again");
    passes.set_value(3.0);
    let mp4_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("MP4 copies for watching")
        .subtitle_lines(0)
        .build();
    let mp4_open = widgets::icon_button("folder-open-symbolic", "Open the mp4 folder");
    mp4_open.set_visible(false);
    let mp4_btn = row_button("_Make MP4 Copies", None);
    mp4_row.add_suffix(&mp4_open);
    mp4_row.add_suffix(&mp4_btn);
    group_add(
        &after,
        &[
            recover_row.upcast_ref(),
            passes.upcast_ref(),
            mp4_row.upcast_ref(),
        ],
    );
    body.append(&after);

    let ui = Rc::new(Ui {
        ctx: ctx.clone(),
        root: scroll.clone(),
        st: RefCell::new(State {
            src,
            parent,
            ..State::default()
        }),
        cam_icon,
        cam_row,
        details,
        details_label,
        fix,
        fix_label,
        tape_row,
        transport,
        name,
        folder_row,
        from,
        blank,
        split,
        manual,
        avi,
        capture_btn,
        open_btn,
        folder_btn,
        panel,
        stats,
        s_tc,
        s_scenes,
        s_frames,
        s_damaged,
        s_elapsed,
        scenes,
        scene_rows: RefCell::default(),
        after,
        passes,
        recover_row,
        recover_btn,
        mp4_row,
        mp4_btn,
        mp4_open,
    });
    ui.sync();
    connect(&ui, &refresh_btn, &choose, &copy_btn);

    // Test hooks: DRIVESALVAGE_UI_TAPE_PROJECT opens a project at start;
    // DRIVESALVAGE_UI_TAPE_RUN=capture|recover|convert starts that job once
    // the camera was looked for (screenshots).
    let run = std::env::var("DRIVESALVAGE_UI_TAPE_RUN").ok();
    if let Some(p) = std::env::var_os("DRIVESALVAGE_UI_TAPE_PROJECT") {
        ui.open_project(PathBuf::from(p), true);
    }
    ui.refresh(Some(Box::new(move |u: &Rc<Ui>| {
        let u = u.clone();
        // The project (if any) loads in the meantime.
        glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || {
            match run.as_deref() {
                Some("capture") => u.capture(),
                Some("recover") => u.recover(),
                Some("convert") => u.convert(),
                _ => {}
            }
        });
    })));

    let mut p = Page::new("tape", "Tape capture", "camera-video-symbolic", scroll);
    let u = ui.clone();
    p.start = Some(Box::new(move || u.capture()));
    let u = ui.clone();
    p.cancel = Some(Box::new(move || u.cancel()));
    let u = ui.clone();
    p.refresh = Some(Box::new(move || u.refresh(None)));
    p.on_show = Some(Box::new(move || {
        // Look again when the page is opened without a camera.
        if !ui.found() {
            ui.refresh(None);
        }
    }));
    p
}

/// The page's signal handlers and the status poll.
fn connect(ui: &Rc<Ui>, refresh_btn: &gtk::Button, choose: &gtk::Button, copy_btn: &gtk::Button) {
    let u = ui.clone();
    refresh_btn.connect_clicked(move |_| u.refresh(None));
    for (t, b) in &ui.transport {
        let (u, t) = (ui.clone(), *t);
        b.connect_clicked(move |_| u.press(t));
    }
    let u = ui.clone();
    ui.name.connect_changed(move |_| u.sync());
    let u = ui.clone();
    ui.manual.connect_active_notify(move |_| u.sync());
    let u = ui.clone();
    choose.connect_clicked(move |_| {
        let u2 = u.clone();
        let initial = u.st.borrow().parent.clone();
        widgets::choose_folder_in(
            &u.ctx.window,
            "Save tapes in",
            initial.is_dir().then_some(initial.as_path()),
            move |p| {
                u2.name.set_text(&tape::next_name(&p));
                u2.st.borrow_mut().parent = p;
                u2.sync();
            },
        );
    });
    let u = ui.clone();
    copy_btn.connect_clicked(move |_| {
        u.ctx.window.clipboard().set_text(&u.fix_label.text());
        u.ctx.toast("Commands copied");
    });
    let u = ui.clone();
    ui.capture_btn.connect_clicked(move |_| u.capture());
    let u = ui.clone();
    ui.recover_btn.connect_clicked(move |_| u.recover());
    let u = ui.clone();
    ui.mp4_btn.connect_clicked(move |_| u.convert());
    let u = ui.clone();
    ui.panel.cancel.connect_clicked(move |_| u.cancel());
    let u = ui.clone();
    ui.open_btn.connect_clicked(move |_| {
        let u2 = u.clone();
        let initial = u.st.borrow().parent.clone();
        widgets::choose_folder_in(
            &u.ctx.window,
            "Open a tape project",
            initial.is_dir().then_some(initial.as_path()),
            move |p| u2.open_project(p, true),
        );
    });
    let u = ui.clone();
    ui.folder_btn.connect_clicked(move |_| {
        if let Some(p) = u.st.borrow().project.as_ref() {
            widgets::open_path(&u.ctx, &p.dir);
        }
    });
    let u = ui.clone();
    ui.mp4_open.connect_clicked(move |_| {
        if let Some(p) = u.st.borrow().project.as_ref() {
            widgets::open_path(&u.ctx, &p.mp4_dir());
        }
    });
    let weak = Rc::downgrade(ui);
    glib::timeout_add_seconds_local(POLL_S, move || match weak.upgrade() {
        Some(u) => {
            u.poll();
            glib::ControlFlow::Continue
        }
        None => glib::ControlFlow::Break,
    });
}
