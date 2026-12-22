// SPDX-License-Identifier: GPL-3.0-or-later
//! Widgets shared by the pages: the live sector map, the job panel
//! (progress, status, cancel), the damaged-files panel and small helpers.
//!
//! Provenance: original code over GTK4/libadwaita.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::damage::{self, FileRow, FileState};
use drivesalvage_appcore::sectormap::{Cell, Delta, SectorMap};
use gtk::{gio, glib, pango};

use crate::app::Ctx;

/// A page body: a scrolled, width-clamped vertical box.
pub fn page_body() -> (gtk::ScrolledWindow, gtk::Box) {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
    body.set_margin_top(18);
    body.set_margin_bottom(24);
    body.set_margin_start(12);
    body.set_margin_end(12);
    let clamp = adw::Clamp::builder()
        .maximum_size(960)
        .tightening_threshold(700)
        .child(&body)
        .build();
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&clamp)
        .build();
    (scroll, body)
}

/// A heading and a description at the top of a page.
pub fn intro(body: &gtk::Box, title: &str, text: &str) {
    let t = gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .wrap(true)
        .css_classes(["title-1"])
        .build();
    t.set_accessible_role(gtk::AccessibleRole::Heading);
    body.append(&t);
    if !text.is_empty() {
        body.append(&label(text, &["dim-label"]));
    }
}

/// A wrapping, selectable, left-aligned label.
pub fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .selectable(true)
        .build();
    for c in classes {
        l.add_css_class(c);
    }
    l
}

/// A button with a label (and an optional style class).
pub fn button(text: &str, class: Option<&str>) -> gtk::Button {
    let b = gtk::Button::with_mnemonic(text);
    if let Some(c) = class {
        b.add_css_class(c);
    }
    b
}

/// An icon-only button with a tooltip and an accessible label.
pub fn icon_button(icon: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(tip));
    b.update_property(&[gtk::accessible::Property::Label(tip)]);
    b.set_valign(gtk::Align::Center);
    b.add_css_class("flat");
    b
}

/// A row of buttons that wraps on narrow windows.
/// Scroll the page so `w` (and what follows it) is in view, once it has
/// been laid out.
pub fn reveal(w: &impl IsA<gtk::Widget>) {
    let w = w.clone().upcast::<gtk::Widget>();
    glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
        let Some(scroll) = w
            .ancestor(gtk::ScrolledWindow::static_type())
            .and_then(|a| a.downcast::<gtk::ScrolledWindow>().ok())
        else {
            return;
        };
        let Some(child) = scroll.child() else { return };
        if let Some(p) = w.compute_point(&child, &gtk::graphene::Point::new(0.0, 0.0)) {
            let adj = scroll.vadjustment();
            let max = (adj.upper() - adj.page_size()).max(adj.lower());
            let target = (f64::from(p.y()) - 12.0).clamp(adj.lower(), max);
            adj.set_value(target);
        }
    });
}

pub fn button_row(buttons: &[&gtk::Button]) -> gtk::FlowBox {
    let b = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .column_spacing(8)
        .row_spacing(8)
        .max_children_per_line(8)
        .homogeneous(false)
        .halign(gtk::Align::Start)
        .build();
    for x in buttons {
        // Natural width in a FlowBox column (not stretched to the column).
        x.set_halign(gtk::Align::Start);
        b.insert(*x, -1);
        if let Some(c) = x.parent() {
            c.set_focusable(false);
        }
    }
    b
}

/// A read-only monospace text view in a frame, for command output.
pub fn text_view(min_height: i32) -> (gtk::ScrolledWindow, gtk::TextView) {
    let v = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(8)
        .right_margin(8)
        .build();
    let s = gtk::ScrolledWindow::builder()
        .min_content_height(min_height)
        .child(&v)
        .css_classes(["card"])
        .build();
    (s, v)
}

fn dialog() -> gtk::FileDialog {
    gtk::FileDialog::builder().modal(true).build()
}

/// Ask for a folder.
pub fn choose_folder(window: &impl IsA<gtk::Window>, title: &str, f: impl Fn(PathBuf) + 'static) {
    choose_folder_in(window, title, None, f);
}

/// Ask for a folder, starting in `initial`.
pub fn choose_folder_in(
    window: &impl IsA<gtk::Window>,
    title: &str,
    initial: Option<&Path>,
    f: impl Fn(PathBuf) + 'static,
) {
    let d = dialog();
    d.set_title(title);
    if let Some(i) = initial {
        d.set_initial_folder(Some(&gio::File::for_path(i)));
    }
    d.select_folder(Some(window), gio::Cancellable::NONE, move |r| {
        if let Some(p) = r.ok().and_then(|f| f.path()) {
            f(p);
        }
    });
}

/// Ask for a file to open, with name patterns.
pub fn choose_file(
    window: &impl IsA<gtk::Window>,
    title: &str,
    filters: &[(&str, &[&str])],
    f: impl Fn(PathBuf) + 'static,
) {
    let d = dialog();
    d.set_title(title);
    if !filters.is_empty() {
        let store = gio::ListStore::new::<gtk::FileFilter>();
        for (name, patterns) in filters {
            let ff = gtk::FileFilter::new();
            ff.set_name(Some(name));
            for p in *patterns {
                ff.add_pattern(p);
            }
            store.append(&ff);
        }
        d.set_filters(Some(&store));
    }
    d.open(Some(window), gio::Cancellable::NONE, move |r| {
        if let Some(p) = r.ok().and_then(|f| f.path()) {
            f(p);
        }
    });
}

/// Ask for one or more files to open.
pub fn choose_files(
    window: &impl IsA<gtk::Window>,
    title: &str,
    f: impl Fn(Vec<PathBuf>) + 'static,
) {
    let d = dialog();
    d.set_title(title);
    d.open_multiple(Some(window), gio::Cancellable::NONE, move |r| {
        let Ok(list) = r else { return };
        let paths: Vec<PathBuf> = (0..list.n_items())
            .filter_map(|i| list.item(i).and_downcast::<gio::File>())
            .filter_map(|f| f.path())
            .collect();
        if !paths.is_empty() {
            f(paths);
        }
    });
}

/// Ask for a new file name.
pub fn choose_save(
    window: &impl IsA<gtk::Window>,
    title: &str,
    initial: &str,
    f: impl Fn(PathBuf) + 'static,
) {
    let d = dialog();
    d.set_title(title);
    d.set_initial_name(Some(initial));
    d.save(Some(window), gio::Cancellable::NONE, move |r| {
        if let Some(p) = r.ok().and_then(|f| f.path()) {
            f(p);
        }
    });
}

/// Open a file or folder with the desktop's default app.
pub fn open_path(ctx: &Ctx, p: &Path) {
    let l = gtk::FileLauncher::new(Some(&gio::File::for_path(p)));
    let ctx2 = ctx.clone();
    l.launch(Some(&ctx.window), gio::Cancellable::NONE, move |r| {
        if let Err(e) = r {
            ctx2.toast(&format!("Cannot open: {e}"));
        }
    });
}

/// Show a file in its folder.
pub fn open_containing(ctx: &Ctx, p: &Path) {
    let l = gtk::FileLauncher::new(Some(&gio::File::for_path(p)));
    let ctx2 = ctx.clone();
    l.open_containing_folder(Some(&ctx.window), gio::Cancellable::NONE, move |r| {
        if let Err(e) = r {
            ctx2.toast(&format!("Cannot open the folder: {e}"));
        }
    });
}

// ---------------------------------------------------------------- sector map

const CELL: f64 = 10.0;
const GAP: f64 = 1.0;

/// The live sector map: a grid of cells, each the worst state of the
/// sectors it covers, with a legend, a summary line and tooltips.
pub struct MapView {
    pub root: gtk::Box,
    area: gtk::DrawingArea,
    caption: gtk::Label,
    legend: Vec<(Cell, gtk::Label, gtk::Box)>,
    model: Rc<RefCell<Option<SectorMap>>>,
    pending_draw: Rc<std::cell::Cell<bool>>,
}

fn grid(w: f64, h: f64) -> (usize, usize) {
    let cols = ((w + GAP) / (CELL + GAP)).floor().max(1.0) as usize;
    let rows = ((h + GAP) / (CELL + GAP)).floor().max(1.0) as usize;
    (cols, rows)
}

impl MapView {
    pub fn new(title: &str) -> Rc<MapView> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let head = gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .css_classes(["heading"])
            .build();
        root.append(&head);
        let area = gtk::DrawingArea::builder()
            .content_height(150)
            .hexpand(true)
            .accessible_role(gtk::AccessibleRole::Img)
            .has_tooltip(true)
            .build();
        area.update_property(&[gtk::accessible::Property::Label(title)]);
        let frame = gtk::Frame::new(None);
        frame.set_child(Some(&area));
        root.append(&frame);
        let legend_box = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .max_children_per_line(6)
            .column_spacing(12)
            .build();
        let mut legend = Vec::new();
        for c in Cell::ALL {
            let item = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let swatch = gtk::DrawingArea::builder()
                .content_width(12)
                .content_height(12)
                .valign(gtk::Align::Center)
                .build();
            swatch.set_draw_func(move |_, cr, w, h| {
                let (r, g, b) = c.rgb();
                cr.set_source_rgb(r, g, b);
                cr.rectangle(0.0, 0.0, f64::from(w), f64::from(h));
                let _ = cr.fill();
            });
            let l = gtk::Label::new(Some(c.label()));
            l.add_css_class("caption");
            item.append(&swatch);
            item.append(&l);
            // Only multi-session CDs have gaps: shown when there are some.
            item.set_visible(c != Cell::Gap);
            legend_box.insert(&item, -1);
            legend.push((c, l, item));
        }
        root.append(&legend_box);
        let caption = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["caption", "dim-label"])
            .label("Nothing read yet")
            .build();
        root.append(&caption);
        let model: Rc<RefCell<Option<SectorMap>>> = Rc::new(RefCell::new(None));
        {
            let model = model.clone();
            area.set_draw_func(move |a, cr, w, h| {
                let (w, h) = (f64::from(w), f64::from(h));
                let fg = a.color();
                let m = model.borrow();
                let Some(m) = m.as_ref().filter(|m| !m.is_empty()) else {
                    cr.set_source_rgba(
                        f64::from(fg.red()),
                        f64::from(fg.green()),
                        f64::from(fg.blue()),
                        0.08,
                    );
                    cr.rectangle(0.0, 0.0, w, h);
                    let _ = cr.fill();
                    return;
                };
                let (cols, rows) = grid(w - 8.0, h - 8.0);
                let buckets = m.buckets(cols * rows);
                let ox = 4.0;
                let oy = 4.0;
                let mut marker = None;
                for (i, b) in buckets.iter().enumerate() {
                    let x = ox + (i % cols) as f64 * (CELL + GAP);
                    let y = oy + (i / cols) as f64 * (CELL + GAP);
                    let (r, g, bl) = b.shown().rgb();
                    cr.set_source_rgb(r, g, bl);
                    cr.rectangle(x, y, CELL, CELL);
                    let _ = cr.fill();
                    if m.position.is_some_and(|p| b.range.contains(&p)) {
                        marker = Some((x, y));
                    }
                }
                if let Some((x, y)) = marker {
                    cr.set_source_rgb(
                        f64::from(fg.red()),
                        f64::from(fg.green()),
                        f64::from(fg.blue()),
                    );
                    cr.set_line_width(2.0);
                    cr.rectangle(x - 1.0, y - 1.0, CELL + 2.0, CELL + 2.0);
                    let _ = cr.stroke();
                }
            });
        }
        {
            let model = model.clone();
            area.connect_query_tooltip(move |a, x, y, _, tip| {
                let m = model.borrow();
                let Some(m) = m.as_ref().filter(|m| !m.is_empty()) else {
                    return false;
                };
                let (cols, rows) = grid(f64::from(a.width()) - 8.0, f64::from(a.height()) - 8.0);
                let cx = ((f64::from(x) - 4.0) / (CELL + GAP)).floor();
                let cy = ((f64::from(y) - 4.0) / (CELL + GAP)).floor();
                if cx < 0.0 || cy < 0.0 || cx as usize >= cols {
                    return false;
                }
                let i = cy as usize * cols + cx as usize;
                let buckets = m.buckets(cols * rows);
                let Some(b) = buckets.get(i) else {
                    return false;
                };
                let unit = m.unit_name;
                let mut text = format!(
                    "{unit}s {} to {}",
                    b.range.start,
                    b.range.end.saturating_sub(1)
                );
                for (c, n) in Cell::ALL.iter().zip(b.counts) {
                    if n > 0 {
                        text.push_str(&format!("\n{}: {n}", c.label()));
                    }
                }
                tip.set_text(Some(&text));
                true
            });
        }
        Rc::new(MapView {
            root,
            area,
            caption,
            legend,
            model,
            pending_draw: Rc::new(std::cell::Cell::new(false)),
        })
    }

    /// Show `m` (or nothing).
    pub fn set(&self, m: Option<SectorMap>) {
        *self.model.borrow_mut() = m;
        self.changed();
    }

    /// Apply changes to the shown map.
    pub fn apply(&self, d: &[Delta]) {
        if let Some(m) = self.model.borrow_mut().as_mut() {
            m.apply(d);
        }
        self.changed();
    }

    pub fn has_map(&self) -> bool {
        self.model.borrow().is_some()
    }

    fn changed(&self) {
        // Redraw at most every 100 ms however fast updates come.
        if !self.pending_draw.replace(true) {
            let (area, pending, caption, model) = (
                self.area.clone(),
                self.pending_draw.clone(),
                self.caption.clone(),
                self.model.clone(),
            );
            let legend: Vec<(Cell, gtk::Label, gtk::Box)> = self.legend.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
                pending.set(false);
                area.queue_draw();
                let m = model.borrow();
                let text = match m.as_ref() {
                    Some(m) if !m.is_empty() => {
                        let r = m.range();
                        let bytes = (r.end - r.start).saturating_mul(m.unit_bytes);
                        format!(
                            "{} {}s ({}): {}",
                            r.end - r.start,
                            m.unit_name,
                            drivesalvage_appcore::human::bytes(bytes),
                            m.summary()
                        )
                    }
                    _ => "Nothing read yet".to_owned(),
                };
                caption.set_text(&text);
                area.update_property(&[gtk::accessible::Property::Description(&text)]);
                let counts = m.as_ref().map(|m| m.counts()).unwrap_or_default();
                for ((c, l, item), n) in legend.iter().zip(counts) {
                    if *c == Cell::Gap {
                        item.set_visible(n > 0);
                    }
                    l.set_text(&if n > 0 {
                        format!("{} ({n})", c.label())
                    } else {
                        c.label().to_owned()
                    });
                }
            });
        }
    }
}

// ---------------------------------------------------------------- job panel

/// How a job ended, for [`JobPanel::finish`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Clean,
    Damaged,
    Stopped,
}

impl End {
    pub fn of(ok: bool) -> End {
        if ok {
            End::Clean
        } else {
            End::Damaged
        }
    }
}

/// Progress, status and the verdict of the page's job, with Cancel.
pub struct JobPanel {
    pub root: gtk::Box,
    pub progress: gtk::ProgressBar,
    pub status: gtk::Label,
    pub verdict: gtk::Label,
    pub cancel: gtk::Button,
    pulse: Rc<std::cell::Cell<Option<glib::SourceId>>>,
}

impl JobPanel {
    pub fn new() -> Rc<JobPanel> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let progress = gtk::ProgressBar::builder()
            .show_text(true)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .build();
        progress.update_property(&[gtk::accessible::Property::Label("Job progress")]);
        let cancel = button("_Cancel", Some("destructive-action"));
        cancel.set_tooltip_text(Some("Stop the job (Ctrl+.). Reads can be resumed later."));
        cancel.set_sensitive(false);
        row.append(&progress);
        row.append(&cancel);
        root.append(&row);
        let status = label("", &["dim-label"]);
        status.set_accessible_role(gtk::AccessibleRole::Status);
        root.append(&status);
        let verdict = label("", &["title-3"]);
        root.append(&verdict);
        root.set_visible(false);
        Rc::new(JobPanel {
            root,
            progress,
            status,
            verdict,
            cancel,
            pulse: Rc::new(std::cell::Cell::new(None)),
        })
    }

    /// A job started.
    pub fn start(&self, what: &str) {
        self.root.set_visible(true);
        self.progress.set_fraction(0.0);
        self.progress.set_text(Some(what));
        self.status.set_text("");
        self.verdict.set_text("");
        self.verdict.remove_css_class("error");
        self.verdict.remove_css_class("success");
        self.cancel.set_sensitive(true);
        self.cancel.set_visible(true);
        self.pulsing(true);
        reveal(&self.root);
    }

    fn pulsing(&self, on: bool) {
        if let Some(id) = self.pulse.take() {
            id.remove();
        }
        if on {
            let p = self.progress.clone();
            self.pulse.set(Some(glib::timeout_add_local(
                std::time::Duration::from_millis(250),
                move || {
                    p.pulse();
                    glib::ControlFlow::Continue
                },
            )));
        }
    }

    pub fn step(&self, s: &str) {
        self.status.set_text(s);
    }

    /// Known progress.
    pub fn fraction(&self, f: f64, text: &str) {
        self.pulsing(false);
        self.progress.set_fraction(f.clamp(0.0, 1.0));
        self.progress.set_text(Some(&format!("{:.1} %", f * 100.0)));
        self.status.set_text(text);
    }

    /// Unknown progress (a step that reports none).
    pub fn busy(&self, text: &str) {
        self.pulsing(true);
        self.progress.set_text(Some(text));
    }

    pub fn cancelling(&self) {
        self.cancel.set_sensitive(false);
        self.status
            .set_text("Cancelling after the current read or step…");
    }

    /// The job ended: completed without problems, completed with damage
    /// found, or stopped (error or cancel).
    pub fn finish(&self, end: End, verdict: &str) {
        self.pulsing(false);
        self.cancel.set_sensitive(false);
        self.cancel.set_visible(false);
        // The verdict says how it ended; the last step's text is stale.
        self.status.set_text("");
        let (text, class) = match end {
            End::Clean => ("Finished", "success"),
            End::Damaged => ("Finished, with damage", "warning"),
            End::Stopped => ("Stopped", "error"),
        };
        if end != End::Stopped {
            self.progress.set_fraction(1.0);
        }
        self.progress.set_text(Some(text));
        self.verdict.set_text(verdict);
        for c in ["success", "warning", "error"] {
            self.verdict.remove_css_class(c);
        }
        self.verdict.add_css_class(class);
    }
}

// ---------------------------------------------------------- damaged files

/// Where the listed files come from, for extraction.
#[derive(Debug, Clone, Default)]
pub struct FilesSource {
    /// The 2048-byte image and its mapfile.
    pub image: Option<PathBuf>,
    pub map: Option<PathBuf>,
    pub session_start: Option<i64>,
    /// The image is raw (2352-byte sectors) starting at this LBA.
    pub raw_first_lba: Option<i64>,
    /// Where intact files were extracted, if they were.
    pub extracted: Option<PathBuf>,
    /// Where to suggest saving damaged files.
    pub suggest_dir: Option<PathBuf>,
}

/// Per-file status with filters and actions: open a file or its folder,
/// and save damaged files with their holes zero-filled.
pub struct FilesPanel {
    pub root: gtk::Box,
    summary: gtk::Label,
    store: gio::ListStore,
    filter: gtk::CustomFilter,
    selection: gtk::SingleSelection,
    source: RefCell<FilesSource>,
    show: Rc<std::cell::Cell<u32>>,
    save: gtk::Button,
}

fn row_of(o: &glib::Object) -> Option<FileRow> {
    o.downcast_ref::<glib::BoxedAnyObject>()
        .map(|b| b.borrow::<FileRow>().clone())
}

fn text_column(
    cv: &gtk::ColumnView,
    title: &str,
    expand: bool,
    f: impl Fn(&FileRow) -> String + 'static,
) {
    let fac = gtk::SignalListItemFactory::new();
    fac.connect_setup(|_, item| {
        let l = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::Middle)
            .build();
        if let Some(i) = item.downcast_ref::<gtk::ListItem>() {
            i.set_child(Some(&l));
        }
    });
    fac.connect_bind(move |_, item| {
        let Some(i) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(r), Some(l)) = (
            i.item().and_then(|o| row_of(&o)),
            i.child().and_downcast::<gtk::Label>(),
        ) else {
            return;
        };
        let t = f(&r);
        l.set_tooltip_text(Some(&t));
        l.set_text(&t);
    });
    let c = gtk::ColumnViewColumn::new(Some(title), Some(fac));
    c.set_expand(expand);
    c.set_resizable(true);
    cv.append_column(&c);
}

impl FilesPanel {
    pub fn new(ctx: &Ctx) -> Rc<FilesPanel> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = gtk::Label::builder()
            .label("Files")
            .xalign(0.0)
            .css_classes(["heading"])
            .hexpand(true)
            .build();
        head.append(&title);
        let show = gtk::DropDown::from_strings(&["All files", "Damaged and lost", "Intact"]);
        show.set_tooltip_text(Some("Which files to list"));
        show.update_property(&[gtk::accessible::Property::Label("Show")]);
        head.append(&show);
        root.append(&head);
        let summary = label("", &["dim-label"]);
        root.append(&summary);
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let shown = Rc::new(std::cell::Cell::new(0u32));
        let filter = {
            let shown = shown.clone();
            gtk::CustomFilter::new(move |o| {
                let Some(r) = row_of(o) else { return false };
                let bad = matches!(r.state, FileState::Damaged | FileState::Lost);
                match shown.get() {
                    1 => bad,
                    2 => !bad,
                    _ => true,
                }
            })
        };
        let model = gtk::FilterListModel::new(Some(store.clone()), Some(filter.clone()));
        let selection = gtk::SingleSelection::new(Some(model));
        selection.set_autoselect(false);
        let cv = gtk::ColumnView::new(Some(selection.clone()));
        cv.add_css_class("data-table");
        cv.update_property(&[gtk::accessible::Property::Label("Files and their status")]);
        text_column(&cv, "Status", false, |r| r.state.label().to_owned());
        text_column(&cv, "File", true, |r| r.path.clone());
        text_column(&cv, "Size", false, |r| {
            r.size
                .map(drivesalvage_appcore::human::bytes)
                .unwrap_or_default()
        });
        text_column(&cv, "Missing", false, |r| {
            if r.bad_bytes > 0 {
                drivesalvage_appcore::human::bytes(r.bad_bytes)
            } else {
                String::new()
            }
        });
        text_column(&cv, "Where", true, FileRow::ranges_text);
        let scroll = gtk::ScrolledWindow::builder()
            .min_content_height(220)
            .max_content_height(420)
            .propagate_natural_height(true)
            .child(&cv)
            .css_classes(["card"])
            .build();
        root.append(&scroll);
        let open_file = button("Open _File", None);
        open_file.set_tooltip_text(Some("Open the selected file (from the extracted files)"));
        let open_folder = button("Open F_older", None);
        open_folder.set_tooltip_text(Some("Show the extracted files"));
        let save = button("_Save Damaged Files…", None);
        save.set_tooltip_text(Some(
            "Save every readable file, damaged ones included: unreadable parts are \
             zero-filled and each damaged file gets a .damage.json listing its holes",
        ));
        root.append(&button_row(&[&open_file, &open_folder, &save]));
        root.set_visible(false);
        let panel = Rc::new(FilesPanel {
            root,
            summary,
            store,
            filter,
            selection,
            source: RefCell::new(FilesSource::default()),
            show: shown,
            save,
        });
        {
            let p = panel.clone();
            show.connect_selected_notify(move |d| {
                p.show.set(d.selected());
                p.filter.changed(gtk::FilterChange::Different);
            });
        }
        {
            let (p, ctx) = (panel.clone(), ctx.clone());
            open_file.connect_clicked(move |_| {
                let Some(r) = p.selection.selected_item().and_then(|o| row_of(&o)) else {
                    ctx.toast("Select a file first");
                    return;
                };
                let Some(dir) = p.source.borrow().extracted.clone() else {
                    ctx.toast(
                        "Extract the files first (Save Damaged Files, or the job's extract option)",
                    );
                    return;
                };
                let f = dir.join(r.path.trim_start_matches('/'));
                if f.exists() {
                    open_path(&ctx, &f);
                } else {
                    ctx.toast(
                        "This file was not extracted (damaged or lost). Use Save Damaged Files.",
                    );
                }
            });
        }
        {
            let (p, ctx) = (panel.clone(), ctx.clone());
            open_folder.connect_clicked(move |_| match p.source.borrow().extracted.clone() {
                Some(d) => open_path(&ctx, &d),
                None => ctx.toast("Nothing extracted yet"),
            });
        }
        {
            let (p, ctx) = (panel.clone(), ctx.clone());
            panel.save.connect_clicked(move |_| p.save_damaged(&ctx));
        }
        panel
    }

    /// Show the files of a `disc files --json` report.
    pub fn set(&self, report: Option<&serde_json::Value>, xa: &[String], source: FilesSource) {
        self.store.remove_all();
        let Some(report) = report else {
            self.root.set_visible(false);
            return;
        };
        let rows = damage::rows(report, xa);
        let c = damage::counts(&rows);
        let objs: Vec<glib::BoxedAnyObject> =
            rows.into_iter().map(glib::BoxedAnyObject::new).collect();
        self.store.extend_from_slice(&objs);
        let mut s = format!("{} intact", c.intact);
        if c.damaged > 0 {
            s.push_str(&format!(
                ", {} damaged ({} missing)",
                c.damaged,
                drivesalvage_appcore::human::bytes(c.bad_bytes)
            ));
        }
        if c.lost > 0 {
            s.push_str(&format!(
                ", {} lost (their directory is unreadable)",
                c.lost
            ));
        }
        self.summary.set_text(&s);
        self.save.set_sensitive(source.image.is_some());
        *self.source.borrow_mut() = source;
        self.root.set_visible(true);
    }

    pub fn set_extracted(&self, dir: PathBuf) {
        self.source.borrow_mut().extracted = Some(dir);
    }

    fn save_damaged(self: &Rc<Self>, ctx: &Ctx) {
        let src = self.source.borrow().clone();
        let Some(image) = src.image.clone() else {
            return;
        };
        let p = self.clone();
        let ctx2 = ctx.clone();
        let initial = src.suggest_dir.clone();
        choose_folder_in(
            &ctx.window,
            "Save files, damaged ones too, into…",
            initial.as_deref(),
            move |dir| {
                let stem = image
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "disc".into());
                let mut dest = dir.join(format!("{stem}-all-files"));
                let mut n = 2;
                while dest.exists() {
                    dest = dir.join(format!("{stem}-all-files-{n}"));
                    n += 1;
                }
                let (image, map) = (image.clone(), src.map.clone());
                let view = drivesalvage_appcore::images::View {
                    session_start: src.session_start,
                    raw_first_lba: src.raw_first_lba,
                };
                let dest2 = dest.clone();
                let (p2, ctx3) = (p.clone(), ctx2.clone());
                p.save.set_sensitive(false);
                crate::runner::job(
                    &ctx2,
                    "Save damaged files",
                    move |stop, update| {
                        drivesalvage_appcore::images::extract(
                            &image,
                            map.as_deref(),
                            view,
                            &dest2,
                            true,
                            stop,
                            update,
                        )
                    },
                    |_| {},
                    move |r| {
                        p2.save.set_sensitive(true);
                        match r {
                            Ok(x) => {
                                p2.set_extracted(dest.clone());
                                ctx3.toast(&x.verdict());
                                x.verdict()
                            }
                            Err(e) => {
                                crate::app::show_error(&ctx3.window, "Files not saved", e);
                                e.clone()
                            }
                        }
                    },
                );
            },
        );
    }
}
