// SPDX-License-Identifier: GPL-3.0-or-later
//! Disc library: archive a box of discs one after another into a library
//! folder with a searchable catalogue (docs/ARCHIVE.md). The batch runs as a
//! job (work log per disc, cancel between steps); with one drive the page
//! shows "Insert the next disc" and the live sector map, with several a card
//! per drive; then this batch's queue, its report when it ends, presets, and
//! the catalogue with search, disc details, duplicates and the HTML index.
//! The states and texts come from `drivesalvage_ui::library` (no GTK there);
//! this file only lays them out. While the opt-in background service runs
//! (docs/SERVICE.md) the page is its client: it shows the service's batch
//! from its event stream and its buttons send API requests
//! (`drivesalvage_ui::service_client`); otherwise batches run in-process.
//!
//! Provenance: original code over the app library and GTK4/libadwaita.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage::archive::{BatchEvent, OnDuplicate, ProtectionPolicy};
use drivesalvage_archive::batch::{BatchReport, Outcome};
use drivesalvage_archive::model::{Entry, Kind};
use drivesalvage_archive::preset::Preset;
use drivesalvage_archive::search;
use drivesalvage_ui::library::{self, BatchOptions, BatchView, DriveCard, DriveState, Live};
use drivesalvage_ui::service_client::{self as svc, Item};
use drivesalvage_ui::{self as engine, Update};
use gtk::{gio, glib};

use super::Page;
use crate::app::Ctx;
use crate::widgets::{self, End, JobPanel, MapView};

/// A callback set after the widgets that call it are built.
type Slot<F> = Rc<RefCell<Option<Rc<F>>>>;
/// Sets the page up for a batch: its drives, the panel's title, and whether
/// the background service runs it.
type Begin = dyn Fn(&[PathBuf], &str, bool);
/// Shows a background service batch: its job, drives and the drives' state.
type Attach = dyn Fn(String, Vec<PathBuf>, Vec<DriveCard>);

#[derive(Default)]
struct PageState {
    job: Option<crate::runner::Job>,
    drives: Vec<PathBuf>,
    entries: Rc<Vec<Entry>>,
    presets: Vec<Preset>,
    /// The chosen preset's read options (they have no row on the page).
    preset: Option<(String, Option<Vec<String>>)>,
    /// The background service's status while it runs: the page is its
    /// client.
    service: Option<svc::Status>,
    /// The service's batch the page shows, and its drives.
    service_job: Option<String>,
    service_drives: Vec<PathBuf>,
    /// The event stream is being read.
    following: bool,
    /// One drive: progress of the service's batch.
    service_live: Option<Live>,
}

impl PageState {
    /// A batch runs (in-process or in the service) and the page shows it.
    fn busy(&self) -> bool {
        self.job.is_some() || self.service_job.is_some()
    }
}

const KINDS: [(&str, Option<Kind>); 6] = [
    ("All files", None),
    ("Photos", Some(Kind::Photo)),
    ("Videos", Some(Kind::Video)),
    ("Audio", Some(Kind::Audio)),
    ("Documents", Some(Kind::Document)),
    ("Other files", Some(Kind::Other)),
];

const DUPLICATES: [(&str, &str, OnDuplicate); 3] = [
    (
        "Skip or finish",
        "A disc already archived completely is skipped; one that still needs a pass is read again",
        OnDuplicate::Auto,
    ),
    (
        "Always skip",
        "Never read a disc that is already in the library",
        OnDuplicate::Skip,
    ),
    (
        "Archive a copy",
        "Read it again into a folder of its own (a second copy of the same disc)",
        OnDuplicate::Copy,
    ),
];

fn clear(list: &gtk::ListBox) {
    while let Some(c) = list.first_child() {
        list.remove(&c);
    }
}

fn row(title: &str, subtitle: &str, icon: Option<&str>) -> adw::ActionRow {
    let r = adw::ActionRow::builder()
        .use_markup(false)
        .title(title)
        .subtitle(subtitle)
        .subtitle_lines(3)
        .build();
    if let Some(i) = icon {
        r.add_prefix(&gtk::Image::from_icon_name(i));
    }
    r
}

fn outcome_icon(o: Outcome) -> &'static str {
    match o {
        Outcome::Done => "emblem-ok-symbolic",
        Outcome::DoneWithErrors | Outcome::NeedsAnotherPass => "dialog-warning-symbolic",
        Outcome::Failed => "dialog-error-symbolic",
        Outcome::Refused => "action-unavailable-symbolic",
        Outcome::Duplicate | Outcome::Skipped => "edit-copy-symbolic",
    }
}

const PROTECTION: [(&str, &str, ProtectionPolicy); 2] = [
    (
        "Copy as is",
        "Archive it like any disc: the image is a sector copy, still encrypted where the disc is. drivesalvage never decrypts",
        ProtectionPolicy::CopyAsIs,
    ),
    (
        "Skip and eject",
        "Record it as refused in the batch report, eject it and go on",
        ProtectionPolicy::Skip,
    ),
];

/// A drive's card (several drives).
#[derive(Clone)]
struct CardView {
    root: gtk::Box,
    title: gtk::Label,
    status: gtk::Label,
    detail: gtk::Label,
    bar: gtk::ProgressBar,
    /// Stops only this drive (background service batches).
    stop: gtk::Button,
}

impl CardView {
    fn new() -> CardView {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.add_css_class("card");
        root.set_size_request(260, -1);
        root.set_margin_top(6);
        root.set_margin_bottom(6);
        let label = |css: &str| {
            let l = gtk::Label::new(None);
            l.set_xalign(0.0);
            l.set_wrap(true);
            l.set_margin_start(12);
            l.set_margin_end(12);
            if !css.is_empty() {
                l.add_css_class(css);
            }
            l
        };
        let title = label("caption");
        title.set_margin_top(10);
        let status = label("title-4");
        let detail = label("dim-label");
        let bar = gtk::ProgressBar::new();
        bar.set_margin_start(12);
        bar.set_margin_end(12);
        bar.set_margin_bottom(12);
        let stop = widgets::button("Stop This _Drive", None);
        stop.set_tooltip_text(Some(
            "This drive finishes its current step and takes no new disc; the other drives go on",
        ));
        stop.set_halign(gtk::Align::Start);
        stop.set_margin_start(12);
        stop.set_margin_bottom(12);
        stop.set_visible(false);
        root.append(&title);
        root.append(&status);
        root.append(&detail);
        root.append(&bar);
        root.append(&stop);
        CardView {
            root,
            title,
            status,
            detail,
            bar,
            stop,
        }
    }

    fn show(&self, c: &DriveCard) {
        self.title.set_text(&c.title());
        self.status.set_text(&c.status());
        self.detail.set_text(&c.detail());
        match c.fraction() {
            Some(f) => self.bar.set_fraction(f),
            None => self.bar.set_fraction(0.0),
        }
        self.bar.set_visible(c.state == DriveState::Working);
        if matches!(c.state, DriveState::Finished | DriveState::Attention) {
            self.stop.set_sensitive(false);
        }
        if c.state == DriveState::Attention {
            self.status.add_css_class("error");
        } else {
            self.status.remove_css_class("error");
        }
    }
}

/// The batch report dialog.
fn show_report(ctx: &Ctx, root: &Path, r: &BatchReport) {
    let v = library::report_view(r);
    let d = adw::Dialog::builder()
        .title(&v.title)
        .content_width(640)
        .content_height(720)
        .build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    let (sc, b) = widgets::page_body();
    let info = adw::PreferencesGroup::builder()
        .title("Batch report")
        .description(&v.headline)
        .build();
    for (t, val) in &v.properties {
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title(t)
            .subtitle(val)
            .subtitle_selectable(true)
            .build();
        row.add_css_class("property");
        info.add(&row);
    }
    b.append(&info);
    let drives = adw::PreferencesGroup::builder().title("Drives").build();
    for (t, sub, attention) in &v.drives {
        drives.add(&row(
            t,
            sub,
            Some(if *attention {
                "dialog-warning-symbolic"
            } else {
                "drive-optical-symbolic"
            }),
        ));
    }
    b.append(&drives);
    let discs = adw::PreferencesGroup::builder()
        .title("Discs")
        .description(if v.discs.is_empty() { "No discs" } else { "" })
        .build();
    for q in &v.discs {
        let r = row(&q.title, &q.subtitle, Some(outcome_icon(q.outcome)));
        if let Some(f) = &q.folder {
            let p = root.join(f);
            let ctx2 = ctx.clone();
            r.set_activatable(true);
            r.connect_activated(move |_| widgets::open_path(&ctx2, &p));
        }
        discs.add(&r);
    }
    b.append(&discs);
    let page = widgets::button("Open Report _Page", None);
    page.set_tooltip_text(Some(
        "The readable report (HTML) in the library's batches folder",
    ));
    {
        let (ctx2, p) = (ctx.clone(), library::report_html(root, &r.id));
        page.connect_clicked(move |_| widgets::open_path(&ctx2, &p));
    }
    b.append(&widgets::button_row(&[&page]));
    tv.set_content(Some(&sc));
    d.set_child(Some(&tv));
    d.present(Some(&ctx.window));
}

/// The library's past batches; a row opens its report.
fn show_batches(ctx: &Ctx, root: &Path, list: &[BatchReport]) {
    let d = adw::Dialog::builder()
        .title("Batch reports")
        .content_width(600)
        .content_height(600)
        .build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    let (sc, b) = widgets::page_body();
    let g = adw::PreferencesGroup::builder()
        .title("Past batches")
        .description(if list.is_empty() {
            "No batch has run in this library yet".to_owned()
        } else {
            format!("{} batch(es), newest first", list.len())
        })
        .build();
    for r in list {
        let (t, sub) = library::report_line(r);
        let w = row(&t, &sub, Some("view-list-symbolic"));
        w.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        w.set_activatable(true);
        let (ctx2, root2, r2) = (ctx.clone(), root.to_owned(), r.clone());
        w.connect_activated(move |_| show_report(&ctx2, &root2, &r2));
        g.add(&w);
    }
    b.append(&g);
    tv.set_content(Some(&sc));
    d.set_child(Some(&tv));
    d.present(Some(&ctx.window));
}

/// "CD · 12 files · 3.4 MB · complete".
fn disc_line(e: &Entry) -> String {
    let mut parts = vec![e
        .record
        .profile
        .clone()
        .unwrap_or_else(|| e.record.medium.to_uppercase())];
    if e.record.content == "audio" {
        parts.push(format!("{} audio tracks", e.audio_tracks.len()));
    } else {
        parts.push(format!("{} files", e.file_count));
    }
    parts.push(engine::human::bytes(e.total_bytes.max(e.record.size_bytes)));
    if let Some(d) = &e.first_date {
        parts.push(match &e.last_date {
            Some(l) if l != d => format!("{d} to {l}"),
            _ => d.clone(),
        });
    }
    parts.push(e.record.state.describe().to_owned());
    if let Some(c) = &e.record.copy_of {
        parts.push(format!("copy of {c}"));
    }
    parts.join(" · ")
}

/// A catalogue thumbnail, scaled to fit a `size`-pixel square.
fn thumb_image(library: &Path, image: &str, size: i32) -> gtk::Image {
    let i = gtk::Image::from_file(library.join("catalogue").join(image));
    i.set_pixel_size(size);
    i
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Archive a box of discs",
        "Insert discs one after another. Each is identified, backed up, checked, its files extracted and \
         catalogued, then the tray opens for the next. Discs already in the library are recognised before \
         they are read. Nothing is ever written to a disc.",
    );

    let s = ctx.settings();
    let lib_group = adw::PreferencesGroup::builder().title("Library").build();
    let lib_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Library folder")
        .subtitle(
            s.archive_library
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| {
                    "Not chosen yet: choose an empty folder for a new library".into()
                }),
        )
        .build();
    let lib_btn = widgets::button("_Choose…", None);
    lib_btn.set_valign(gtk::Align::Center);
    lib_row.add_suffix(&lib_btn);
    lib_row.set_activatable_widget(Some(&lib_btn));
    lib_group.add(&lib_row);
    let drive_model = gtk::StringList::new(&[]);
    let drive = adw::ComboRow::builder()
        .title("Optical drive")
        .model(&drive_model)
        .build();
    lib_group.add(&drive);
    let batch_name = adw::EntryRow::builder()
        .title("Batch name (optional, for the batch report)")
        .build();
    lib_group.add(&batch_name);
    body.append(&lib_group);

    // Background work: each a choice, all off by default.
    let bg_group = adw::PreferencesGroup::builder()
        .title("Background")
        .description("Optional, and off until you switch it on")
        .build();
    let background = adw::SwitchRow::builder()
        .title("Keep archiving in the background")
        .subtitle(
            "A small service archives the discs you insert into this library, also while the app \
             is closed. Its batches show on this page. Off: batches run only while the app runs them",
        )
        .build();
    bg_group.add(&background);
    let intake = adw::SwitchRow::builder()
        .title("Take in new discs")
        .subtitle("Off: the background service finishes the discs it has and starts no new ones")
        .active(true)
        .visible(false)
        .build();
    bg_group.add(&intake);
    let names = adw::SwitchRow::builder()
        .title("Name audio CDs from MusicBrainz")
        .subtitle(
            "After an audio CD is archived, its disc ID is looked up at musicbrainz.org (online). \
             Several matches: the disc is marked \"needs a name\"",
        )
        .active(s.archive_names)
        .build();
    bg_group.add(&names);
    let weekly = adw::SwitchRow::builder()
        .title("Check the library every week")
        .subtitle(
            "A systemd user timer re-hashes the archived files to find bit rot (as Check Library)",
        )
        .build();
    bg_group.add(&weekly);
    body.append(&bg_group);

    let preset_group = adw::PreferencesGroup::builder().title("Preset").build();
    let preset_model = gtk::StringList::new(&["None"]);
    let preset = adw::ComboRow::builder()
        .title("Preset")
        .subtitle("Named settings kept in the library (archive preset save)")
        .model(&preset_model)
        .build();
    let save_preset = widgets::button("Save _as Preset…", None);
    save_preset.set_valign(gtk::Align::Center);
    preset.add_suffix(&save_preset);
    preset_group.add(&preset);
    body.append(&preset_group);

    let opts = adw::PreferencesGroup::builder().title("Each disc").build();
    let passes = adw::SpinRow::with_range(1.0, 99.0, 1.0);
    passes.set_title("Read passes");
    passes.set_subtitle("One forward pass, then retries of the sectors that failed");
    passes.set_value(f64::from(s.passes));
    opts.add(&passes);
    let minutes = adw::SpinRow::with_range(0.0, 600.0, 5.0);
    minutes.set_title("Minutes per disc");
    minutes.set_subtitle(
        "A disc that needs longer is saved as far as it got and put on the \"needs another pass\" list (0: no limit)",
    );
    minutes.set_value(f64::from(s.archive_minutes));
    opts.add(&minutes);
    let dup_model = gtk::StringList::new(&DUPLICATES.map(|d| d.0));
    let dups = adw::ComboRow::builder()
        .title("Discs already in the library")
        .subtitle(DUPLICATES[0].1)
        .model(&dup_model)
        .build();
    opts.add(&dups);
    let extract = adw::SwitchRow::builder()
        .title("Extract files")
        .subtitle(
            "Copy every file into the disc's folder, for search, thumbnails and the HTML index",
        )
        .active(s.extract)
        .build();
    opts.add(&extract);
    let sound = adw::SwitchRow::builder()
        .title("Sound when a disc is done")
        .subtitle("And a desktop notification, when those are on in Settings")
        .active(s.archive_sound)
        .build();
    opts.add(&sound);
    let prot_model = gtk::StringList::new(&PROTECTION.map(|d| d.0));
    let protection = adw::ComboRow::builder()
        .title("Copy-protected discs")
        .subtitle(PROTECTION[0].1)
        .model(&prot_model)
        .build();
    opts.add(&protection);
    body.append(&opts);

    let limits = adw::PreferencesGroup::builder().title("Limits").build();
    let max_discs = adw::SpinRow::with_range(0.0, 10_000.0, 1.0);
    max_discs.set_title("Stop after this many discs");
    max_discs.set_subtitle("All drives together (0: no limit)");
    limits.add(&max_discs);
    let max_failures = adw::SpinRow::with_range(0.0, 99.0, 1.0);
    max_failures.set_title("Failed discs in a row before a drive stops");
    max_failures
        .set_subtitle("That drive then needs attention; the other drives go on (0: never stop)");
    max_failures.set_value(3.0);
    limits.add(&max_failures);
    body.append(&limits);

    let start = widgets::button("_Start Batch", Some("suggested-action"));
    start.add_css_class("pill");
    let retry = widgets::button("_Retry Discs That Need Another Pass", None);
    retry.set_tooltip_text(Some(
        "Insert discs from the \"needs another pass\" list: each is read again where it failed; other discs are ejected",
    ));
    body.append(&widgets::button_row(&[&start, &retry]));

    // "Insert the next disc".
    let insert = gtk::Box::new(gtk::Orientation::Vertical, 6);
    insert.set_margin_top(12);
    insert.set_margin_bottom(12);
    let insert_icon = gtk::Image::from_icon_name("media-optical-symbolic");
    insert_icon.set_pixel_size(64);
    insert_icon.add_css_class("dim-label");
    insert.append(&insert_icon);
    let insert_title = gtk::Label::new(Some("Insert the next disc"));
    insert_title.add_css_class("title-1");
    insert.append(&insert_title);
    let insert_text = gtk::Label::new(Some(
        "Close the tray: reading starts by itself. Stop ends the batch after the current step.",
    ));
    insert_text.set_wrap(true);
    insert_text.set_justify(gtk::Justification::Center);
    insert_text.add_css_class("dim-label");
    insert.append(&insert_text);
    insert.set_visible(false);
    body.append(&insert);

    let panel = JobPanel::new();
    panel.cancel.set_label("_Stop Batch");
    body.append(&panel.root);
    // Several drives: a card each.
    let cards_box = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(3)
        .min_children_per_line(1)
        .column_spacing(12)
        .homogeneous(true)
        .build();
    cards_box.set_visible(false);
    body.append(&cards_box);
    let cards: Rc<RefCell<Vec<CardView>>> = Rc::new(RefCell::new(Vec::new()));
    let view: Rc<RefCell<BatchView>> = Rc::new(RefCell::new(BatchView::new(&[])));
    let map = MapView::new("Sector map of this disc");
    map.root.set_visible(false);
    body.append(&map.root);

    let queue_group = adw::PreferencesGroup::builder()
        .title("This batch")
        .description("No discs yet")
        .build();
    let queue = gtk::ListBox::new();
    queue.add_css_class("boxed-list");
    queue.set_selection_mode(gtk::SelectionMode::None);
    queue_group.add(&queue);
    queue_group.set_visible(false);
    body.append(&queue_group);

    // The catalogue.
    let cat_group = adw::PreferencesGroup::builder()
        .title("Catalogue")
        .description("Every disc in the library")
        .build();
    let search_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let search_entry = gtk::SearchEntry::builder()
        .placeholder_text("Search labels, notes, file names, dates…")
        .hexpand(true)
        .build();
    let kind = gtk::DropDown::from_strings(&KINDS.map(|k| k.0));
    kind.set_tooltip_text(Some("Only files of this kind"));
    search_box.append(&search_entry);
    search_box.append(&kind);
    search_box.set_margin_bottom(6);
    cat_group.add(&search_box);
    let results = gtk::ListBox::new();
    results.add_css_class("boxed-list");
    results.set_selection_mode(gtk::SelectionMode::None);
    cat_group.add(&results);
    let dup_btn = widgets::button("_Duplicates…", None);
    let html_btn = widgets::button("Export _HTML Index", None);
    html_btn.set_tooltip_text(Some(
        "Write an offline index.html with thumbnails into the library's html folder",
    ));
    let open_lib = widgets::button("Open _Library Folder", None);
    let rebuild_btn = widgets::button("Re_build Catalogue", None);
    rebuild_btn.set_tooltip_text(Some(
        "Rebuild the catalogue from the disc folders (after moving or deleting a folder by hand)",
    ));
    let reports_btn = widgets::button("Batch _Reports…", None);
    reports_btn.set_tooltip_text(Some("The report of every batch run in this library"));
    let check_btn = widgets::button("_Check Library…", None);
    check_btn.set_tooltip_text(Some(
        "Re-hash the archived images and files to find bit rot, missing or unreadable files",
    ));
    let cat_actions = widgets::button_row(&[
        &dup_btn,
        &html_btn,
        &reports_btn,
        &open_lib,
        &rebuild_btn,
        &check_btn,
    ]);
    cat_actions.set_margin_top(6);
    cat_group.add(&cat_actions);
    body.append(&cat_group);

    let state = Rc::new(RefCell::new(PageState::default()));
    let library_path = Rc::new(RefCell::new(
        std::env::var_os("DRIVESALVAGE_UI_LIBRARY")
            .map(PathBuf::from)
            .or(s.archive_library.clone()),
    ));
    if let Some(p) = library_path.borrow().as_ref() {
        lib_row.set_subtitle(&p.display().to_string());
    }

    let refresh = {
        let (state, library_path, start, retry, drive, lib_btn, panel, preset) = (
            state.clone(),
            library_path.clone(),
            start.clone(),
            retry.clone(),
            drive.clone(),
            lib_btn.clone(),
            panel.clone(),
            preset.clone(),
        );
        let (dup_btn, html_btn, open_lib, rebuild_btn) = (
            dup_btn.clone(),
            html_btn.clone(),
            open_lib.clone(),
            rebuild_btn.clone(),
        );
        move || {
            let s = state.borrow();
            let running = s.busy();
            let has_lib = library_path.borrow().is_some();
            let has_drive = !s.drives.is_empty();
            let has_entries = !s.entries.is_empty();
            start.set_sensitive(!running && has_lib && has_drive);
            start.set_tooltip_text(Some(if !has_lib {
                "Choose a library folder first"
            } else if !has_drive {
                "No optical drive found"
            } else if s.service.is_some() {
                "The background service archives discs until you stop (Ctrl+Return)"
            } else {
                "Archive discs until you stop (Ctrl+Return)"
            }));
            let pending = s.entries.iter().any(|e| e.record.state.needs_pass());
            retry.set_sensitive(!running && has_drive && pending);
            drive.set_sensitive(!running);
            lib_btn.set_sensitive(!running);
            preset.set_sensitive(!running && has_lib);
            panel.cancel.set_sensitive(running);
            for b in [&dup_btn, &html_btn, &rebuild_btn] {
                b.set_sensitive(!running && has_entries);
            }
            open_lib.set_sensitive(has_lib);
        }
    };
    let refresh = Rc::new(refresh);

    // The catalogue list: every disc, or the search hits. Its rows open the
    // disc details, set below.
    let details_slot: Slot<dyn Fn(Entry)> = Rc::new(RefCell::new(None));
    let show_results: Rc<dyn Fn()> = {
        let (state, library_path, results, search_entry, kind) = (
            state.clone(),
            library_path.clone(),
            results.clone(),
            search_entry.clone(),
            kind.clone(),
        );
        let od = details_slot.clone();
        let f = Rc::new(move || {
            clear(&results);
            let entries = state.borrow().entries.clone();
            let Some(root) = library_path.borrow().clone() else {
                results.append(&row(
                    "No library chosen",
                    "Choose a library folder above",
                    None,
                ));
                return;
            };
            if entries.is_empty() {
                results.append(&row(
                    "The library is empty",
                    "Start a batch and insert the first disc",
                    None,
                ));
                return;
            }
            let words: Vec<String> = search_entry
                .text()
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            let k = KINDS.get(kind.selected() as usize).and_then(|k| k.1);
            let shown: Vec<(usize, Option<Vec<String>>)> = if words.is_empty() && k.is_none() {
                (0..entries.len()).map(|i| (i, None)).collect()
            } else {
                search::search(&entries, &words, k)
                    .into_iter()
                    .filter_map(|h| {
                        let i = entries.iter().position(|e| e.record.id == h.id)?;
                        let files = (!h.whole_disc || k.is_some())
                            .then(|| h.files.iter().map(|f| f.path.clone()).collect());
                        Some((i, files))
                    })
                    .collect()
            };
            if shown.is_empty() {
                results.append(&row("Nothing found", "Try fewer or other words", None));
            }
            for (i, files) in shown.into_iter().take(500) {
                let e = &entries[i];
                let mut sub = disc_line(e);
                if let Some(f) = &files {
                    let names: Vec<&str> = f
                        .iter()
                        .take(4)
                        .map(|p| p.rsplit('/').next().unwrap_or(p))
                        .collect();
                    sub.push_str(&format!(
                        "\n{} matching file{}: {}{}",
                        f.len(),
                        if f.len() == 1 { "" } else { "s" },
                        names.join(", "),
                        if f.len() > 4 { ", …" } else { "" }
                    ));
                }
                let r = row(e.name(), &sub, None);
                match e.thumbnails.first() {
                    Some(t) => r.add_prefix(&thumb_image(&root, &t.image, 48)),
                    None => {
                        let icon = gtk::Image::from_icon_name(if e.record.content == "audio" {
                            "audio-x-generic-symbolic"
                        } else {
                            "media-optical-symbolic"
                        });
                        icon.set_pixel_size(32);
                        icon.set_size_request(48, 48);
                        r.add_prefix(&icon);
                    }
                }
                if e.record.state.needs_pass() {
                    r.add_suffix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
                }
                r.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                r.set_activatable(true);
                let (od, e) = (od.clone(), e.clone());
                r.connect_activated(move |_| {
                    if let Some(f) = od.borrow().as_ref() {
                        f(e.clone());
                    }
                });
                results.append(&r);
            }
        });
        f
    };

    // Filling the preset list (not a choice of the user's).
    let filling = Rc::new(std::cell::Cell::new(false));
    // Setting the Background switches from their state (likewise).
    let bg_filling = Rc::new(std::cell::Cell::new(false));
    let reload: Rc<dyn Fn()> = {
        let (state, library_path, show_results, refresh, cat_group) = (
            state.clone(),
            library_path.clone(),
            show_results.clone(),
            refresh.clone(),
            cat_group.clone(),
        );
        let (preset, preset_model, filling) =
            (preset.clone(), preset_model.clone(), filling.clone());
        let ctx = ctx.clone();
        // DRIVESALVAGE_UI_LIBRARY_REPORT=ID (or "latest") opens a batch
        // report once (screenshots).
        let report_once = Rc::new(RefCell::new(
            std::env::var("DRIVESALVAGE_UI_LIBRARY_REPORT").ok(),
        ));
        // DRIVESALVAGE_UI_LIBRARY_OPEN=ID opens a disc's details once
        // (screenshots).
        let open_once = Rc::new(RefCell::new(
            std::env::var("DRIVESALVAGE_UI_LIBRARY_OPEN").ok(),
        ));
        let slot = details_slot.clone();
        Rc::new(move || {
            let Some(root) = library_path.borrow().clone() else {
                show_results();
                refresh();
                return;
            };
            let (state, show_results, refresh, cat_group, open_once, slot) = (
                state.clone(),
                show_results.clone(),
                refresh.clone(),
                cat_group.clone(),
                open_once.clone(),
                slot.clone(),
            );
            let (preset, preset_model, filling, report_once, ctx) = (
                preset.clone(),
                preset_model.clone(),
                filling.clone(),
                report_once.clone(),
                ctx.clone(),
            );
            let root2 = root.clone();
            crate::runner::background(
                move || {
                    let presets = library::presets(&root).unwrap_or_default();
                    let report = std::env::var("DRIVESALVAGE_UI_LIBRARY_REPORT")
                        .ok()
                        .and_then(|id| {
                            if id == "latest" {
                                library::batches(&root).ok()?.into_iter().next()
                            } else {
                                library::report(&root, &id).ok()
                            }
                        });
                    (library::load(&root), presets, report)
                },
                move |(r, presets, report)| {
                    {
                        let mut s = state.borrow_mut();
                        let chosen = s.preset.as_ref().map(|p| p.0.to_lowercase());
                        let mut names = vec!["None".to_owned()];
                        names.extend(presets.iter().map(|p| p.name.clone()));
                        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                        filling.set(true);
                        preset_model.splice(0, preset_model.n_items(), &refs);
                        let at = chosen
                            .and_then(|c| presets.iter().position(|p| p.name.to_lowercase() == c))
                            .map_or(0, |i| i + 1);
                        preset.set_selected(at as u32);
                        filling.set(false);
                        if at == 0 {
                            s.preset = None;
                        }
                        s.presets = presets;
                    }
                    if let (Some(_), Some(r)) = (report_once.borrow_mut().take(), report) {
                        show_report(&ctx, &root2, &r);
                    }
                    match r {
                        Ok(entries) => {
                            let retry = entries
                                .iter()
                                .filter(|e| e.record.state.needs_pass())
                                .count();
                            let files: u64 = entries.iter().map(|e| e.file_count).sum();
                            cat_group.set_description(Some(&format!(
                                "{} disc{} · {files} files{}",
                                entries.len(),
                                if entries.len() == 1 { "" } else { "s" },
                                if retry > 0 {
                                    format!(" · {retry} need another pass")
                                } else {
                                    String::new()
                                }
                            )));
                            state.borrow_mut().entries = Rc::new(entries);
                        }
                        Err(e) => {
                            cat_group.set_description(Some(&engine::human::error(&e)));
                            state.borrow_mut().entries = Rc::new(Vec::new());
                        }
                    }
                    show_results();
                    refresh();
                    if let Some(id) = open_once.borrow_mut().take() {
                        let e = state
                            .borrow()
                            .entries
                            .iter()
                            .find(|e| e.record.id.starts_with(&id))
                            .cloned();
                        if let (Some(e), Some(f)) = (e, slot.borrow().clone()) {
                            f(e);
                        }
                    }
                },
            );
        })
    };

    {
        let show_results1 = show_results.clone();
        search_entry.connect_search_changed(move |_| show_results1());
        let show_results2 = show_results.clone();
        kind.connect_selected_notify(move |_| show_results2());
    }

    // Settings.
    {
        let ctx2 = ctx.clone();
        passes.connect_value_notify(move |p| {
            let v = p.value() as u32;
            if ctx2.settings().passes != v {
                ctx2.update_settings(|s| s.passes = v);
            }
        });
        let ctx2 = ctx.clone();
        minutes.connect_value_notify(move |p| {
            let v = p.value() as u32;
            if ctx2.settings().archive_minutes != v {
                ctx2.update_settings(|s| s.archive_minutes = v);
            }
        });
        let ctx2 = ctx.clone();
        extract.connect_active_notify(move |w| {
            let v = w.is_active();
            if ctx2.settings().extract != v {
                ctx2.update_settings(|s| s.extract = v);
            }
        });
        let ctx2 = ctx.clone();
        sound.connect_active_notify(move |w| {
            let v = w.is_active();
            if ctx2.settings().archive_sound != v {
                ctx2.update_settings(|s| s.archive_sound = v);
            }
        });
        dups.connect_selected_notify(|d| {
            if let Some(x) = DUPLICATES.get(d.selected() as usize) {
                d.set_subtitle(x.1);
            }
        });
        let (passes, minutes, extract, sound) = (
            passes.clone(),
            minutes.clone(),
            extract.clone(),
            sound.clone(),
        );
        ctx.on_settings_changed(move |s| {
            if passes.value() as u32 != s.passes {
                passes.set_value(f64::from(s.passes));
            }
            if minutes.value() as u32 != s.archive_minutes {
                minutes.set_value(f64::from(s.archive_minutes));
            }
            if extract.is_active() != s.extract {
                extract.set_active(s.extract);
            }
            if sound.is_active() != s.archive_sound {
                sound.set_active(s.archive_sound);
            }
        });
    }
    // The page's rows as batch options.
    let options: Rc<dyn Fn(PathBuf, Vec<PathBuf>) -> BatchOptions> = {
        let (state, dups, protection, max_discs, max_failures, batch_name) = (
            state.clone(),
            dups.clone(),
            protection.clone(),
            max_discs.clone(),
            max_failures.clone(),
            batch_name.clone(),
        );
        Rc::new(move |root, drives| {
            let mut o = BatchOptions::new(root, drives);
            o.on_duplicate = DUPLICATES
                .get(dups.selected() as usize)
                .map_or(OnDuplicate::Auto, |d| d.2);
            o.protection = PROTECTION
                .get(protection.selected() as usize)
                .map_or(ProtectionPolicy::CopyAsIs, |d| d.2);
            o.max_discs = Some(max_discs.value() as u32).filter(|n| *n > 0);
            o.max_failures = Some(max_failures.value() as u32).filter(|n| *n > 0);
            let n = batch_name.text().trim().to_owned();
            o.name = (!n.is_empty()).then_some(n);
            if let Some((name, read)) = &state.borrow().preset {
                o.preset = Some(name.clone());
                o.preset_read_options = read.clone();
            }
            o
        })
    };
    protection.connect_selected_notify(|d| {
        if let Some(x) = PROTECTION.get(d.selected() as usize) {
            d.set_subtitle(x.1);
        }
    });
    // A preset fills the rows.
    {
        let (ctx2, state, library_path, options, filling) = (
            ctx.clone(),
            state.clone(),
            library_path.clone(),
            options.clone(),
            filling.clone(),
        );
        let (dups, protection, max_discs, max_failures) = (
            dups.clone(),
            protection.clone(),
            max_discs.clone(),
            max_failures.clone(),
        );
        preset.connect_selected_notify(move |row| {
            if filling.get() {
                return;
            }
            let i = row.selected() as usize;
            let Some(p) = i
                .checked_sub(1)
                .and_then(|i| state.borrow().presets.get(i).cloned())
            else {
                state.borrow_mut().preset = None;
                row.set_subtitle("Named settings kept in the library (archive preset save)");
                return;
            };
            let Some(root) = library_path.borrow().clone() else {
                return;
            };
            let mut s = ctx2.settings();
            let mut o = options(root, Vec::new());
            if let Err(e) = library::apply_preset(&p, &mut s, &mut o) {
                crate::app::show_error(&ctx2.window, "Cannot use this preset", &e);
                row.set_selected(0);
                return;
            }
            ctx2.update_settings(|x| {
                x.passes = s.passes;
                x.archive_minutes = s.archive_minutes;
                x.extract = s.extract;
                x.archive_sound = s.archive_sound;
            });
            if let Some(i) = DUPLICATES.iter().position(|d| d.2 == o.on_duplicate) {
                dups.set_selected(i as u32);
            }
            if let Some(i) = PROTECTION.iter().position(|d| d.2 == o.protection) {
                protection.set_selected(i as u32);
            }
            max_discs.set_value(f64::from(o.max_discs.unwrap_or(0)));
            max_failures.set_value(f64::from(o.max_failures.unwrap_or(0)));
            row.set_subtitle(&drivesalvage::archive::preset_line(&p));
            state.borrow_mut().preset = Some((p.name.clone(), o.preset_read_options));
        });
    }
    // Save the rows as a preset.
    {
        let (ctx2, state, library_path, options, reload) = (
            ctx.clone(),
            state.clone(),
            library_path.clone(),
            options.clone(),
            reload.clone(),
        );
        save_preset.connect_clicked(move |_| {
            let Some(root) = library_path.borrow().clone() else {
                return;
            };
            let a = adw::AlertDialog::new(
                Some("Save as preset"),
                Some("The current settings, kept in the library for the next batch (and for archive run --preset)."),
            );
            let name = gtk::Entry::builder()
                .placeholder_text("Name, for example Scratched CDs")
                .activates_default(true)
                .build();
            if let Some((n, _)) = &state.borrow().preset {
                name.set_text(n);
            }
            a.set_extra_child(Some(&name));
            a.add_responses(&[("cancel", "_Cancel"), ("save", "_Save")]);
            a.set_response_appearance("save", adw::ResponseAppearance::Suggested);
            a.set_default_response(Some("save"));
            a.set_close_response("cancel");
            let (ctx3, state, options, reload) =
                (ctx2.clone(), state.clone(), options.clone(), reload.clone());
            a.connect_response(None, move |_, r| {
                if r != "save" {
                    return;
                }
                let n = name.text().trim().to_owned();
                let o = options(root.clone(), Vec::new());
                let exists = state
                    .borrow()
                    .presets
                    .iter()
                    .any(|p| p.name.eq_ignore_ascii_case(&n));
                match library::save_preset(&o, &ctx3.settings(), &n, "", exists) {
                    Ok(p) => {
                        ctx3.toast(&format!("Preset {} saved", p.name));
                        state.borrow_mut().preset = Some((p.name, p.read_options));
                        reload();
                    }
                    Err(e) => crate::app::show_error(&ctx3.window, "Cannot save the preset", &e),
                }
            });
            a.present(Some(&ctx2.window));
        });
    }
    {
        let (ctx2, library_path) = (ctx.clone(), library_path.clone());
        reports_btn.connect_clicked(move |_| {
            let Some(root) = library_path.borrow().clone() else {
                return;
            };
            let (ctx3, root2) = (ctx2.clone(), root.clone());
            crate::runner::background(
                move || library::batches(&root),
                move |r| match r {
                    Ok(list) => show_batches(&ctx3, &root2, &list),
                    Err(e) => {
                        crate::app::show_error(&ctx3.window, "Cannot read the batch reports", &e)
                    }
                },
            );
        });
    }
    {
        let (ctx2, lib_row, library_path, reload) = (
            ctx.clone(),
            lib_row.clone(),
            library_path.clone(),
            reload.clone(),
        );
        lib_btn.connect_clicked(move |_| {
            let (ctx3, lib_row, library_path, reload) = (
                ctx2.clone(),
                lib_row.clone(),
                library_path.clone(),
                reload.clone(),
            );
            let initial = library_path.borrow().clone();
            widgets::choose_folder_in(
                &ctx2.window,
                "Choose the library folder (an empty folder starts a new library)",
                initial.as_deref(),
                move |p| {
                    let usable = drivesalvage_archive::Library::is_library(&p)
                        || std::fs::read_dir(&p).is_ok_and(|mut d| d.next().is_none());
                    if !usable {
                        crate::app::show_error(
                            &ctx3.window,
                            "Not a disc library",
                            "This folder has other files in it. Choose a library folder, or an empty folder for a new library.",
                        );
                        return;
                    }
                    lib_row.set_subtitle(&p.display().to_string());
                    *library_path.borrow_mut() = Some(p.clone());
                    ctx3.update_settings(|s| s.archive_library = Some(p));
                    reload();
                },
            );
        });
    }

    // The batch view, set up for a batch on `drives` (in-process, or the
    // background service's with `client`).
    let begin: Rc<Begin> = {
        let (ctx, panel, map, queue, queue_group) = (
            ctx.clone(),
            panel.clone(),
            map.clone(),
            queue.clone(),
            queue_group.clone(),
        );
        let (cards_box, cards, view) = (cards_box.clone(), cards.clone(), view.clone());
        Rc::new(move |drives: &[PathBuf], title: &str, client: bool| {
            *view.borrow_mut() = BatchView::new(drives);
            // Cards for several drives.
            while let Some(c) = cards_box.first_child() {
                cards_box.remove(&c);
            }
            let multi = drives.len() > 1;
            {
                let mut cv = cards.borrow_mut();
                cv.clear();
                if multi {
                    for c in &view.borrow().cards {
                        let w = CardView::new();
                        w.show(c);
                        if client {
                            w.stop.set_visible(true);
                            let (ctx2, path) = (ctx.clone(), c.path.clone());
                            w.stop.connect_clicked(move |b| {
                                b.set_sensitive(false);
                                let (ctx3, b2, path) = (ctx2.clone(), b.clone(), path.clone());
                                crate::runner::background(
                                    move || svc::stop_drive(&path),
                                    move |r| {
                                        if let Err(e) = r {
                                            b2.set_sensitive(true);
                                            ctx3.toast(&e);
                                        }
                                    },
                                );
                            });
                        }
                        cards_box.insert(&w.root, -1);
                        cv.push(w);
                    }
                }
            }
            cards_box.set_visible(multi);
            clear(&queue);
            queue_group.set_visible(true);
            queue_group.set_description(Some("No discs yet"));
            panel.start(title);
            map.set(None);
            map.root.set_visible(false);
        })
    };
    // Progress and the sector map (one drive).
    let apply_update: Rc<dyn Fn(Update)> = {
        let (panel, map) = (panel.clone(), map.clone());
        Rc::new(move |u| match u {
            Update::Step(t) => panel.step(&t),
            Update::Progress {
                done,
                total,
                failed,
                speed,
                eta,
            } => panel.fraction(
                done as f64 / total.max(1) as f64,
                &format!(
                    "{done} of {total} sectors · {failed} failed · {}/s · about {} left",
                    engine::human::bytes(speed as u64),
                    engine::human::duration(eta)
                ),
            ),
            Update::Fraction(Some(f), t) => panel.fraction(f, &t),
            Update::Fraction(None, t) => panel.busy(&t),
            Update::MapReset(m) => {
                map.root.set_visible(true);
                map.set(Some(*m));
            }
            Update::Map(d) => map.apply(&d),
            Update::Audio(_) => {}
        })
    };
    // Batch events: the insert prompt, the cards and the queue.
    let on_event: Rc<dyn Fn(Option<usize>, BatchEvent)> = {
        let (ctx2, state, insert2, queue2, queue_group2, reload2, panel4) = (
            ctx.clone(),
            state.clone(),
            insert.clone(),
            queue.clone(),
            queue_group.clone(),
            reload.clone(),
            panel.clone(),
        );
        let (view2, cards2) = (view.clone(), cards.clone());
        Rc::new(move |d: Option<usize>, e: BatchEvent| {
            let fx = view2.borrow_mut().event(d, &e);
            let v = view2.borrow();
            if let Some(i) = fx.card {
                if let (Some(w), Some(c)) = (cards2.borrow().get(i), v.cards.get(i)) {
                    w.show(c);
                }
            }
            if v.multi() {
                if !matches!(e, BatchEvent::Read { .. }) {
                    panel4.step(&if v.all_waiting() {
                        "Insert discs into the drives".to_owned()
                    } else {
                        v.totals()
                    });
                }
            } else if let Some(c) = v.cards.first() {
                insert2.set_visible(c.state == DriveState::Waiting);
                match &e {
                    BatchEvent::Waiting { .. } => panel4.step("Waiting for a disc"),
                    BatchEvent::Found { label, .. } => {
                        panel4.step(&format!("Identifying {label}…"))
                    }
                    BatchEvent::Decision { reason, .. } => panel4.step(reason),
                    BatchEvent::Attention { reason } => panel4.step(reason),
                    _ => {}
                }
            }
            if fx.row {
                if let Some(q) = v.rows.last() {
                    let r = row(&q.title, &q.subtitle, Some(outcome_icon(q.outcome)));
                    if let Some(folder) = q.folder.clone() {
                        let open =
                            widgets::icon_button("folder-open-symbolic", "Open the disc's folder");
                        open.set_valign(gtk::Align::Center);
                        let ctx3 = ctx2.clone();
                        open.connect_clicked(move |_| widgets::open_path(&ctx3, &folder));
                        r.add_suffix(&open);
                    }
                    queue2.prepend(&r);
                }
                queue_group2.set_description(Some(&v.totals()));
            }
            if let Some((title, body)) = &fx.notify {
                if ctx2.settings().archive_sound {
                    if let Some(d) = gtk::gdk::Display::default() {
                        d.beep();
                    }
                }
                // The background service sends its own desktop alerts.
                if ctx2.settings().notify && state.borrow().service_job.is_none() {
                    let n = gio::Notification::new(title);
                    n.set_body(Some(body));
                    ctx2.app.send_notification(Some("disc-library"), &n);
                }
            }
            if let Some(t) = &fx.toast {
                ctx2.toast(t);
            }
            drop(v);
            if fx.reload {
                reload2();
            }
        })
    };

    // The batch.
    let launch: Rc<dyn Fn(bool, Option<String>)> = {
        let (ctx, state, library_path, drive, panel, insert) = (
            ctx.clone(),
            state.clone(),
            library_path.clone(),
            drive.clone(),
            panel.clone(),
            insert.clone(),
        );
        let (refresh, reload, options) = (refresh.clone(), reload.clone(), options.clone());
        let (begin, apply_update, on_event) =
            (begin.clone(), apply_update.clone(), on_event.clone());
        Rc::new(move |retry: bool, only: Option<String>| {
            if state.borrow().busy() {
                return;
            }
            let Some(root) = library_path.borrow().clone() else {
                return;
            };
            // The last choice is "All N drives at once" (two or more).
            let drives: Vec<PathBuf> = {
                let s = state.borrow();
                let i = drive.selected() as usize;
                match s.drives.get(i) {
                    Some(d) => vec![d.clone()],
                    None if i == s.drives.len() && s.drives.len() > 1 => s.drives.clone(),
                    None => return,
                }
            };
            let settings = ctx.settings();
            if let Some(e) = settings.drive_state_errors().first() {
                crate::app::show_error(&ctx.window, "Check the drive settings", e);
                return;
            }
            let mut o = options(root.clone(), drives.clone());
            o.retry = retry;
            o.only_disc = only;
            if state.borrow().service.is_some() {
                // The background service runs it; its event stream shows it.
                let a = library::run_args(&o, &settings);
                let job = format!("app-{}", glib::real_time());
                let ctx2 = ctx.clone();
                crate::runner::background(
                    move || svc::start(&a, &job),
                    move |r| match r {
                        Ok(_) => ctx2.toast("Batch started in the background service"),
                        Err(e) => crate::app::show_error(
                            &ctx2.window,
                            "The background service did not start the batch",
                            &e,
                        ),
                    },
                );
                return;
            }
            begin(
                &drives,
                if retry {
                    "Retrying discs that need another pass…"
                } else if drives.len() > 1 {
                    "Archiving discs in several drives…"
                } else {
                    "Archiving discs…"
                },
                false,
            );
            let (etx, erx) = async_channel::unbounded::<(Option<usize>, BatchEvent)>();
            let apply = apply_update.clone();
            let (panel3, state3, refresh3, reload3, insert3, ctx3, root3) = (
                panel.clone(),
                state.clone(),
                refresh.clone(),
                reload.clone(),
                insert.clone(),
                ctx.clone(),
                root.clone(),
            );
            let job = crate::runner::job(
                &ctx,
                if retry {
                    "Disc library retry"
                } else {
                    "Disc library batch"
                },
                move |stop, up| {
                    library::batch(&o, &settings, stop, up, &mut |d, e| {
                        let _ = etx.send_blocking((d, e.clone()));
                    })
                },
                move |u| apply(u),
                move |r: &engine::Result<drivesalvage::archive::Summary>| {
                    state3.borrow_mut().job = None;
                    insert3.set_visible(false);
                    let text = match r {
                        Ok(s) => {
                            let mut t = format!(
                                "Batch ended ({}): {} archived, {} skipped, {} failed",
                                s.ended,
                                s.archived.len(),
                                s.skipped.len(),
                                s.failed.len()
                            );
                            if !s.refused.is_empty() {
                                t.push_str(&format!(", {} refused", s.refused.len()));
                            }
                            if !s.needs_another_pass.is_empty() {
                                t.push_str(&format!(
                                    " · {} disc(s) need another pass",
                                    s.needs_another_pass.len()
                                ));
                            }
                            let attention = s.drives.iter().any(|d| d.attention.is_some());
                            let end = if s.ended == "stopped" {
                                End::Stopped
                            } else {
                                End::of(
                                    s.failed.is_empty()
                                        && s.needs_another_pass.is_empty()
                                        && !attention,
                                )
                            };
                            panel3.finish(end, &t);
                            // The batch report.
                            let (ctx4, root4, id) = (ctx3.clone(), root3.clone(), s.batch.clone());
                            crate::runner::background(
                                move || library::report(&root4, &id).map(|r| (root4, r)),
                                move |r| {
                                    if let Ok((root, r)) = r {
                                        show_report(&ctx4, &root, &r);
                                    }
                                },
                            );
                            t
                        }
                        Err(e) => {
                            let e = engine::human::error(e);
                            panel3.finish(End::Stopped, &e);
                            e
                        }
                    };
                    refresh3();
                    reload3();
                    text
                },
            );
            state.borrow_mut().job = Some(job);
            let on_event = on_event.clone();
            glib::spawn_future_local(async move {
                while let Ok((d, e)) = erx.recv().await {
                    on_event(d, e);
                }
            });
            refresh();
        })
    };

    // Client mode: the background service's batches, from its event stream.
    let poll_slot: Slot<dyn Fn()> = Rc::new(RefCell::new(None));
    let poll_later = {
        let poll_slot = poll_slot.clone();
        move || {
            if let Some(p) = poll_slot.borrow().clone() {
                p();
            }
        }
    };
    // A service batch the page shows from now on.
    let attach: Rc<Attach> = {
        let (state, begin, refresh, view, cards, insert) = (
            state.clone(),
            begin.clone(),
            refresh.clone(),
            view.clone(),
            cards.clone(),
            insert.clone(),
        );
        Rc::new(
            move |job: String, drives: Vec<PathBuf>, now: Vec<DriveCard>| {
                {
                    let mut s = state.borrow_mut();
                    s.service_job = Some(job);
                    s.service_live = (drives.len() == 1).then(Live::default);
                    s.service_drives = drives.clone();
                }
                begin(&drives, "Archiving discs in the background service…", true);
                // A batch that already runs: its drives as the service sees them.
                let mut v = view.borrow_mut();
                for (i, c) in v.cards.iter_mut().enumerate() {
                    if let Some(n) = now.iter().find(|n| n.path == c.path) {
                        *c = n.clone();
                    }
                    if let Some(w) = cards.borrow().get(i) {
                        w.show(c);
                    }
                }
                if !v.multi() {
                    insert.set_visible(
                        v.cards
                            .first()
                            .is_some_and(|c| c.state == DriveState::Waiting),
                    );
                }
                drop(v);
                refresh();
            },
        )
    };
    let follow: Rc<dyn Fn()> = {
        let (ctx, state, panel, insert, library_path) = (
            ctx.clone(),
            state.clone(),
            panel.clone(),
            insert.clone(),
            library_path.clone(),
        );
        let (refresh, reload, attach, on_event, apply_update, view) = (
            refresh.clone(),
            reload.clone(),
            attach.clone(),
            on_event.clone(),
            apply_update.clone(),
            view.clone(),
        );
        let poll_later = poll_later.clone();
        Rc::new(move || {
            if std::mem::replace(&mut state.borrow_mut().following, true) {
                return;
            }
            let (tx, rx) = async_channel::unbounded::<serde_json::Value>();
            let spawned = std::thread::Builder::new()
                .name("service-events".into())
                .spawn(move || {
                    let Ok(mut s) = svc::subscribe() else {
                        return;
                    };
                    while let Some(v) = s.next_line() {
                        if tx.send_blocking(v).is_err() {
                            break;
                        }
                    }
                });
            if spawned.is_err() {
                state.borrow_mut().following = false;
                return;
            }
            let (ctx, state, panel, insert, library_path) = (
                ctx.clone(),
                state.clone(),
                panel.clone(),
                insert.clone(),
                library_path.clone(),
            );
            let (refresh, reload, attach, on_event, apply_update, view) = (
                refresh.clone(),
                reload.clone(),
                attach.clone(),
                on_event.clone(),
                apply_update.clone(),
                view.clone(),
            );
            let poll_later = poll_later.clone();
            glib::spawn_future_local(async move {
                while let Ok(v) = rx.recv().await {
                    let drives = state.borrow().service_drives.clone();
                    let Some(it) = svc::item(&v, &drives) else {
                        continue;
                    };
                    match it {
                        Item::JobStarted { .. } | Item::Changed => poll_later(),
                        Item::Event {
                            job,
                            drive,
                            event: BatchEvent::BatchStarted { drives, .. },
                        } => {
                            if state.borrow().job.is_some() {
                                continue;
                            }
                            attach(job.unwrap_or_default(), drives.clone(), Vec::new());
                            on_event(
                                drive,
                                BatchEvent::BatchStarted {
                                    batch: v["batch"].as_str().unwrap_or_default().to_owned(),
                                    name: v["name"].as_str().map(str::to_owned),
                                    kind: "run",
                                    drives,
                                },
                            );
                        }
                        Item::Event { job, drive, event } => {
                            let shown = state.borrow().service_job.clone();
                            if shown.is_none() || job.is_some() && job != shown {
                                continue;
                            }
                            let mut updates = Vec::new();
                            if let Some(l) = state.borrow_mut().service_live.as_mut() {
                                l.event(&event, &mut |u| updates.push(u));
                            }
                            for u in updates {
                                apply_update(u);
                            }
                            on_event(drive, event);
                        }
                        Item::JobEnded {
                            job,
                            state: how,
                            batch,
                            result,
                        } => {
                            if state.borrow().service_job.as_deref() != Some(job.as_str()) {
                                poll_later();
                                continue;
                            }
                            {
                                let mut s = state.borrow_mut();
                                s.service_job = None;
                                s.service_live = None;
                            }
                            insert.set_visible(false);
                            let v = view.borrow();
                            let c = &v.counts;
                            let text = format!(
                                "Background batch ended ({}): {}",
                                result.unwrap_or_else(|| how.clone()),
                                v.totals()
                            );
                            let end = if how == "done" {
                                End::of(c.failed == 0 && c.needs_another_pass == 0)
                            } else {
                                End::Stopped
                            };
                            drop(v);
                            panel.finish(end, &text);
                            if let (Some(id), Some(root)) = (batch, library_path.borrow().clone()) {
                                let ctx2 = ctx.clone();
                                crate::runner::background(
                                    move || library::report(&root, &id).map(|r| (root, r)),
                                    move |r| {
                                        if let Ok((root, r)) = r {
                                            show_report(&ctx2, &root, &r);
                                        }
                                    },
                                );
                            }
                            refresh();
                            reload();
                            poll_later();
                        }
                    }
                }
                // The stream ended: the service stopped (or went quiet).
                state.borrow_mut().following = false;
                let was = {
                    let mut s = state.borrow_mut();
                    s.service_live = None;
                    s.service_job.take()
                };
                if was.is_some() {
                    insert.set_visible(false);
                    panel.finish(
                        End::Stopped,
                        "The background service stopped; its batch goes on when it starts again",
                    );
                }
                refresh();
                poll_later();
            });
        })
    };
    // The service's status: client mode on or off, intake, an attached batch.
    let poll: Rc<dyn Fn()> = {
        let (state, intake, bg_group, refresh, follow, attach) = (
            state.clone(),
            intake.clone(),
            bg_group.clone(),
            refresh.clone(),
            follow.clone(),
            attach.clone(),
        );
        let bg_filling = bg_filling.clone();
        Rc::new(move || {
            let (state, intake, bg_group, refresh, follow, attach) = (
                state.clone(),
                intake.clone(),
                bg_group.clone(),
                refresh.clone(),
                follow.clone(),
                attach.clone(),
            );
            let bg_filling = bg_filling.clone();
            crate::runner::background(
                || {
                    if svc::running() {
                        svc::status().ok()
                    } else {
                        None
                    }
                },
                move |st: Option<svc::Status>| {
                    bg_filling.set(true);
                    intake.set_visible(st.is_some());
                    if let Some(s) = &st {
                        intake.set_active(!s.intake_paused);
                    }
                    bg_filling.set(false);
                    bg_group.set_description(Some(&match &st {
                        Some(s) => format!(
                            "The background service runs{}{}",
                            match &s.library {
                                Some(l) => format!(" · library {}", l.display()),
                                None => String::new(),
                            },
                            match (s.batch.is_some(), s.queued) {
                                (true, 0) => " · a batch runs".to_owned(),
                                (true, n) => format!(" · a batch runs, {n} waiting"),
                                (false, 0) => " · waiting for a disc".to_owned(),
                                (false, n) => format!(" · {n} batch(es) waiting"),
                            }
                        ),
                        None => "Optional, and off until you switch it on".to_owned(),
                    }));
                    let attach_to = {
                        let mut s = state.borrow_mut();
                        s.service = st.clone();
                        match st.as_ref().and_then(|x| x.batch.clone()) {
                            Some(b) if s.job.is_none() && s.service_job.is_none() => Some(b),
                            _ => None,
                        }
                    };
                    let now = st.as_ref().map(|x| x.cards.clone()).unwrap_or_default();
                    if st.is_some() {
                        follow();
                    }
                    if let Some(b) = attach_to {
                        attach(b.job, b.drives, now);
                    }
                    refresh();
                },
            );
        })
    };
    *poll_slot.borrow_mut() = Some(poll.clone());
    {
        let (poll, scroll) = (poll.clone(), scroll.clone());
        glib::timeout_add_seconds_local(5, move || {
            if scroll.is_mapped() {
                poll();
            }
            glib::ControlFlow::Continue
        });
    }

    // The Background switches.
    {
        let (ctx2, library_path1, poll1, filling) = (
            ctx.clone(),
            library_path.clone(),
            poll.clone(),
            bg_filling.clone(),
        );
        background.connect_active_notify(move |r| {
            if filling.get() {
                return;
            }
            let on = r.is_active();
            let lib = library_path1.borrow().clone();
            let names = ctx2.settings().archive_names;
            r.set_sensitive(false);
            let (ctx3, r2, poll, filling) =
                (ctx2.clone(), r.clone(), poll1.clone(), filling.clone());
            crate::runner::background(
                move || svc::set_background(on, lib.as_deref(), names),
                move |res| {
                    r2.set_sensitive(true);
                    match res {
                        Ok(()) => {
                            ctx3.toast(if on {
                                "Archiving in the background is on"
                            } else {
                                "Archiving in the background is off"
                            });
                            // It needs a moment to answer on its socket.
                            let poll2 = poll.clone();
                            glib::timeout_add_seconds_local_once(2, move || poll2());
                            poll();
                        }
                        Err(e) => {
                            filling.set(true);
                            r2.set_active(!on);
                            filling.set(false);
                            crate::app::show_error(
                                &ctx3.window,
                                "Cannot switch the background service",
                                &e,
                            );
                        }
                    }
                },
            );
        });
        let (ctx2, poll, filling) = (ctx.clone(), poll.clone(), bg_filling.clone());
        intake.connect_active_notify(move |r| {
            if filling.get() {
                return;
            }
            let paused = !r.is_active();
            let (ctx3, poll) = (ctx2.clone(), poll.clone());
            crate::runner::background(
                move || svc::set_intake(paused),
                move |res| {
                    if let Err(e) = res {
                        ctx3.toast(&e);
                    }
                    poll();
                },
            );
        });
        let ctx2 = ctx.clone();
        names.connect_active_notify(move |r| {
            let on = r.is_active();
            if ctx2.settings().archive_names != on {
                ctx2.update_settings(|s| s.archive_names = on);
            }
            let ctx3 = ctx2.clone();
            crate::runner::background(
                move || svc::set_names(on),
                move |res| {
                    if let Err(e) = res {
                        ctx3.toast(&e);
                    }
                },
            );
        });
        let (ctx2, library_path, filling) = (ctx.clone(), library_path.clone(), bg_filling.clone());
        weekly.connect_active_notify(move |r| {
            if filling.get() {
                return;
            }
            let on = r.is_active();
            let Some(lib) = library_path.borrow().clone() else {
                filling.set(true);
                r.set_active(false);
                filling.set(false);
                ctx2.toast("Choose the library folder first");
                return;
            };
            r.set_sensitive(false);
            let (ctx3, r2, filling) = (ctx2.clone(), r.clone(), filling.clone());
            crate::runner::background(
                move || svc::set_library_check(&lib, on),
                move |res| {
                    r2.set_sensitive(true);
                    if let Err(e) = res {
                        filling.set(true);
                        r2.set_active(!on);
                        filling.set(false);
                        crate::app::show_error(&ctx3.window, "Cannot switch the library check", &e);
                    }
                },
            );
        });
    }
    // The switches' states (systemd).
    let read_switches: Rc<dyn Fn()> = {
        let (library_path, background, weekly, filling) = (
            library_path.clone(),
            background.clone(),
            weekly.clone(),
            bg_filling.clone(),
        );
        Rc::new(move || {
            let lib = library_path.borrow().clone();
            let (background, weekly, filling) =
                (background.clone(), weekly.clone(), filling.clone());
            crate::runner::background(
                move || {
                    (
                        svc::background_on(),
                        lib.as_deref().is_some_and(svc::library_check_on),
                    )
                },
                move |(bg, check)| {
                    filling.set(true);
                    background.set_active(bg);
                    weekly.set_active(check);
                    filling.set(false);
                },
            );
        })
    };
    read_switches();
    // Another library: its check timer, and the service archives into it.
    {
        let (ctx2, library_path, background, read_switches) = (
            ctx.clone(),
            library_path.clone(),
            background.clone(),
            read_switches.clone(),
        );
        lib_row.connect_subtitle_notify(move |_| {
            read_switches();
            let Some(lib) = library_path.borrow().clone() else {
                return;
            };
            if background.is_active() {
                let ctx3 = ctx2.clone();
                crate::runner::background(
                    move || svc::set_library(&lib),
                    move |r| {
                        if let Err(e) = r {
                            ctx3.toast(&e);
                        }
                    },
                );
            }
        });
    }
    {
        let launch1 = launch.clone();
        start.connect_clicked(move |_| launch1(false, None));
        let launch2 = launch.clone();
        retry.connect_clicked(move |_| launch2(true, None));
    }
    let cancel = {
        let (ctx, state, panel) = (ctx.clone(), state.clone(), panel.clone());
        Rc::new(move || {
            if let Some(j) = &state.borrow().job {
                j.cancel();
                panel.cancelling();
            } else if let Some(job) = state.borrow().service_job.clone() {
                panel.cancelling();
                let ctx2 = ctx.clone();
                crate::runner::background(
                    move || svc::stop(Some(&job)),
                    move |r| {
                        if let Err(e) = r {
                            ctx2.toast(&e);
                        }
                    },
                );
            }
        })
    };
    {
        let cancel = cancel.clone();
        panel.cancel.connect_clicked(move |_| cancel());
    }

    // Disc details.
    let details: Rc<dyn Fn(Entry)> = {
        let (ctx, library_path, reload, launch, state) = (
            ctx.clone(),
            library_path.clone(),
            reload.clone(),
            launch.clone(),
            state.clone(),
        );
        Rc::new(move |e: Entry| {
            let Some(root) = library_path.borrow().clone() else {
                return;
            };
            let folder = root.join(&e.folder);
            let d = adw::Dialog::builder()
                .title(e.name())
                .content_width(640)
                .content_height(720)
                .build();
            let tv = adw::ToolbarView::new();
            tv.add_top_bar(&adw::HeaderBar::new());
            let (sc, b) = widgets::page_body();
            let info = adw::PreferencesGroup::builder().title("Disc").build();
            let r = &e.record;
            let mut rows = vec![
                ("Identity", format!("{} (label {})", r.id, r.label)),
                ("Medium", disc_line(&e)),
                ("State", format!("{}: {}", r.state.describe(), r.verdict)),
                (
                    "Archived",
                    format!(
                        "{} · {} read run(s), {} reading · {}",
                        r.archived,
                        r.runs,
                        engine::human::duration(r.read_seconds),
                        r.drives.join(", ")
                    ),
                ),
                ("Folder", folder.display().to_string()),
            ];
            if !r.damage.is_none() {
                rows.push((
                    "Damage",
                    format!(
                        "{} unreadable sectors · {} damaged files · {} missing",
                        r.damage.unreadable_sectors,
                        r.damage.damaged_files,
                        engine::human::bytes(r.damage.missing_bytes)
                    ),
                ));
            }
            if let Some(v) = &r.volume {
                rows.push((
                    "Volume",
                    format!(
                        "{}{}{}",
                        v.id,
                        v.created
                            .as_ref()
                            .map(|c| format!(" · created {c}"))
                            .unwrap_or_default(),
                        if v.application.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", v.application)
                        }
                    ),
                ));
            }
            for (t, v) in rows {
                let row = adw::ActionRow::builder()
                    .use_markup(false)
                    .title(t)
                    .subtitle(v)
                    .subtitle_selectable(true)
                    .build();
                row.add_css_class("property");
                info.add(&row);
            }
            b.append(&info);
            if !e.thumbnails.is_empty() {
                let fb = gtk::FlowBox::builder()
                    .selection_mode(gtk::SelectionMode::None)
                    .max_children_per_line(6)
                    .column_spacing(6)
                    .row_spacing(6)
                    .build();
                for t in &e.thumbnails {
                    let p = thumb_image(&root, &t.image, 96);
                    p.set_tooltip_text(Some(&t.file));
                    fb.insert(&p, -1);
                }
                b.append(&fb);
            }
            let notes_group = adw::PreferencesGroup::builder().title("Notes").build();
            let title = adw::EntryRow::builder().title("Title").build();
            title.set_text(r.title.as_deref().unwrap_or(""));
            notes_group.add(&title);
            let (nsc, notes) = widgets::text_view(80);
            notes.set_editable(true);
            notes.set_monospace(false);
            notes.buffer().set_text(r.notes.as_deref().unwrap_or(""));
            notes_group.add(&nsc);
            b.append(&notes_group);
            let save = widgets::button("_Save Notes", Some("suggested-action"));
            let open = widgets::button("Open _Folder", None);
            let again = widgets::button("_Read Again", None);
            again.set_tooltip_text(Some(
                "Read this disc again where it failed: insert it when asked",
            ));
            again.set_visible(r.state.needs_pass());
            again.set_sensitive(state.borrow().job.is_none());
            b.append(&widgets::button_row(&[&save, &open, &again]));
            if e.record.content == "audio" {
                let g = adw::PreferencesGroup::builder()
                    .title("Audio tracks")
                    .build();
                for t in &e.audio_tracks {
                    g.add(&row(
                        &format!("Track {}", t.number),
                        &engine::human::duration(t.sectors as f64 / 75.0),
                        None,
                    ));
                }
                b.append(&g);
            }
            if !e.files.is_empty() {
                let g = adw::PreferencesGroup::builder()
                    .title("Files")
                    .description(if e.files.len() > 300 {
                        format!("The first 300 of {} files", e.files.len())
                    } else {
                        format!("{} files", e.files.len())
                    })
                    .build();
                let list = gtk::ListBox::new();
                list.add_css_class("boxed-list");
                list.set_selection_mode(gtk::SelectionMode::None);
                for f in e.files.iter().take(300) {
                    let r = row(
                        &f.path,
                        &format!(
                            "{} · {}{}",
                            engine::human::bytes(f.size),
                            f.status,
                            f.mtime
                                .as_ref()
                                .map(|m| format!(" · {m}"))
                                .unwrap_or_default()
                        ),
                        None,
                    );
                    if let Some(c) = &f.copy {
                        let p = folder.join(c);
                        let ctx3 = ctx.clone();
                        r.set_activatable(true);
                        r.connect_activated(move |_| widgets::open_path(&ctx3, &p));
                    }
                    list.append(&r);
                }
                g.add(&list);
                b.append(&g);
            }
            tv.set_content(Some(&sc));
            d.set_child(Some(&tv));
            {
                let (ctx2, root, id, reload, d2) = (
                    ctx.clone(),
                    root.clone(),
                    r.id.clone(),
                    reload.clone(),
                    d.clone(),
                );
                save.connect_clicked(move |_| {
                    let buf = notes.buffer();
                    let text = buf
                        .text(&buf.start_iter(), &buf.end_iter(), false)
                        .to_string();
                    let t = title.text().to_string();
                    let (ctx3, reload, d3, root, id) = (
                        ctx2.clone(),
                        reload.clone(),
                        d2.clone(),
                        root.clone(),
                        id.clone(),
                    );
                    crate::runner::background(
                        move || library::save_note(&root, &id, &t, &text),
                        move |r| match r {
                            Ok(_) => {
                                ctx3.toast("Notes saved");
                                d3.close();
                                reload();
                            }
                            Err(e) => {
                                crate::app::show_error(&ctx3.window, "Cannot save the notes", &e)
                            }
                        },
                    );
                });
            }
            {
                let (ctx2, f) = (ctx.clone(), folder.clone());
                open.connect_clicked(move |_| widgets::open_path(&ctx2, &f));
            }
            {
                let (launch, id, d2) = (launch.clone(), r.id.clone(), d.clone());
                again.connect_clicked(move |_| {
                    d2.close();
                    launch(true, Some(id.clone()));
                });
            }
            d.present(Some(&ctx.window));
        })
    };
    *details_slot.borrow_mut() = Some(details);

    // Duplicates.
    {
        let (ctx2, state) = (ctx.clone(), state.clone());
        dup_btn.connect_clicked(move |_| {
            let entries = state.borrow().entries.clone();
            let dup = search::duplicates(&entries);
            let d = adw::Dialog::builder()
                .title("Duplicates")
                .content_width(640)
                .content_height(640)
                .build();
            let tv = adw::ToolbarView::new();
            tv.add_top_bar(&adw::HeaderBar::new());
            let (sc, b) = widgets::page_body();
            let discs = adw::PreferencesGroup::builder()
                .title("The same disc more than once")
                .description(if dup.discs.is_empty() {
                    "None".to_owned()
                } else {
                    format!("{} disc(s) archived more than once", dup.discs.len())
                })
                .build();
            for g in &dup.discs {
                discs.add(&row(
                    g.name,
                    &g.discs.join(", "),
                    Some("media-optical-symbolic"),
                ));
            }
            b.append(&discs);
            let files = adw::PreferencesGroup::builder()
                .title("Files on several discs")
                .description(format!(
                    "{} file(s) on more than one disc · {} could be saved",
                    dup.files_on_several_discs,
                    engine::human::bytes(dup.redundant_bytes)
                ))
                .build();
            for g in dup.files.iter().take(300) {
                let name = g.places.first().map_or("", |p| p.path);
                let places: Vec<String> = g
                    .places
                    .iter()
                    .map(|p| format!("{}: {}", p.disc_name, p.path))
                    .collect();
                files.add(&row(
                    name.rsplit('/').next().unwrap_or(name),
                    &format!("{} · {}", engine::human::bytes(g.size), places.join("; ")),
                    Some("edit-copy-symbolic"),
                ));
            }
            b.append(&files);
            tv.set_content(Some(&sc));
            d.set_child(Some(&tv));
            d.present(Some(&ctx2.window));
        });
    }
    // HTML index.
    let export: Rc<dyn Fn(bool)> = {
        let (ctx, library_path) = (ctx.clone(), library_path.clone());
        let me: Slot<dyn Fn(bool)> = Rc::new(RefCell::new(None));
        let me2 = me.clone();
        let f: Rc<dyn Fn(bool)> = Rc::new(move |force: bool| {
            let Some(root) = library_path.borrow().clone() else {
                return;
            };
            let dir = root.join("html");
            let (ctx2, dir2, me3) = (ctx.clone(), dir.clone(), me2.clone());
            crate::runner::background(
                move || library::export_html(&root, &dir, force),
                move |r| match r {
                    Ok(n) => {
                        let _ = engine::log(
                            None,
                            "archive-export-html",
                            serde_json::json!({"dir":dir2,"discs":n}),
                        );
                        ctx2.toast(&format!("HTML index of {n} disc(s) saved"));
                        widgets::open_path(&ctx2, &dir2.join("index.html"));
                    }
                    Err(e) if !force && e.contains("not empty") => {
                        let a = adw::AlertDialog::new(
                            Some("Replace the HTML index?"),
                            Some("The library's html folder already has an index. Write it again with the current catalogue?"),
                        );
                        a.add_responses(&[("cancel", "_Cancel"), ("replace", "_Replace")]);
                        a.set_response_appearance("replace", adw::ResponseAppearance::Suggested);
                        a.set_close_response("cancel");
                        let me4 = me3.clone();
                        a.connect_response(None, move |_, r| {
                            if r == "replace" {
                                if let Some(f) = me4.borrow().as_ref() {
                                    f(true);
                                }
                            }
                        });
                        a.present(Some(&ctx2.window));
                    }
                    Err(e) => {
                        crate::app::show_error(&ctx2.window, "Cannot write the HTML index", &e)
                    }
                },
            );
        });
        *me.borrow_mut() = Some(f.clone());
        f
    };
    {
        let export = export.clone();
        html_btn.connect_clicked(move |_| export(false));
    }
    {
        let (ctx2, library_path) = (ctx.clone(), library_path.clone());
        open_lib.connect_clicked(move |_| {
            if let Some(p) = library_path.borrow().as_ref() {
                widgets::open_path(&ctx2, p);
            }
        });
    }
    // Library check: usable whenever a library is chosen.
    open_lib
        .bind_property("sensitive", &check_btn, "sensitive")
        .sync_create()
        .build();
    super::library_check::attach(ctx, &check_btn, library_path.clone());
    {
        let (ctx2, library_path, reload) = (ctx.clone(), library_path.clone(), reload.clone());
        rebuild_btn.connect_clicked(move |_| {
            let Some(root) = library_path.borrow().clone() else {
                return;
            };
            let (ctx3, reload) = (ctx2.clone(), reload.clone());
            crate::runner::job(
                &ctx2,
                "Rebuild the catalogue",
                move |stop, _| library::rebuild(&root, stop),
                |_| {},
                move |r| {
                    reload();
                    match r {
                        Ok(b) => format!("Catalogue rebuilt: {} discs, {} files", b.discs, b.files),
                        Err(e) => {
                            crate::app::show_error(&ctx3.window, "Cannot rebuild the catalogue", e);
                            e.clone()
                        }
                    }
                },
            );
        });
    }

    // Drives.
    let probe = {
        let (state, drive, drive_model, refresh) = (
            state.clone(),
            drive.clone(),
            drive_model.clone(),
            refresh.clone(),
        );
        Rc::new(move || {
            if state.borrow().busy() {
                return;
            }
            let (state, drive, drive_model, refresh) = (
                state.clone(),
                drive.clone(),
                drive_model.clone(),
                refresh.clone(),
            );
            crate::runner::background(
                || {
                    // DRIVESALVAGE_UI_LIBRARY_DRIVES=A,B,C: exactly these
                    // drives (tests and screenshots on virtual drives).
                    if let Ok(v) = std::env::var("DRIVESALVAGE_UI_LIBRARY_DRIVES") {
                        return v
                            .split(',')
                            .filter(|p| !p.trim().is_empty())
                            .map(|p| PathBuf::from(p.trim()))
                            .collect();
                    }
                    let mut list = engine::disks::optical_drives();
                    if let Some(p) = std::env::var_os("DRIVESALVAGE_UI_LIBRARY_DRIVE") {
                        let p = PathBuf::from(p);
                        list.retain(|d| d != &p);
                        list.insert(0, p);
                    }
                    list
                },
                move |list: Vec<PathBuf>| {
                    let mut s = state.borrow_mut();
                    if s.drives != list {
                        let mut labels: Vec<String> =
                            list.iter().map(|p| p.display().to_string()).collect();
                        if list.len() > 1 {
                            labels.push(format!("All {} drives at once", list.len()));
                        }
                        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
                        drive_model.splice(0, drive_model.n_items(), &refs);
                        s.drives = list;
                        if !s.drives.is_empty() {
                            // DRIVESALVAGE_UI_LIBRARY_ALL=1 starts on "All".
                            let all = s.drives.len() > 1
                                && std::env::var_os("DRIVESALVAGE_UI_LIBRARY_ALL").is_some();
                            drive.set_selected(if all { s.drives.len() as u32 } else { 0 });
                        }
                        drive.set_subtitle(if s.drives.is_empty() {
                            "No optical drive found"
                        } else {
                            ""
                        });
                    }
                    drop(s);
                    refresh();
                },
            );
        })
    };
    probe();
    reload();
    if let Some(q) = std::env::var_os("DRIVESALVAGE_UI_LIBRARY_SEARCH") {
        search_entry.set_text(&q.to_string_lossy());
    }

    poll();
    // DRIVESALVAGE_UI_LIBRARY_SCROLL=PX scrolls the page down (screenshots
    // of a running batch).
    if let Some(px) = std::env::var("DRIVESALVAGE_UI_LIBRARY_SCROLL")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
    {
        // Again later: a button that takes the focus scrolls the page too.
        for ms in [1500, 3000] {
            let scroll = scroll.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(ms), move || {
                scroll.vadjustment().set_value(px);
            });
        }
    }

    let mut p = Page::new("library", "Disc library", "view-grid-symbolic", scroll);
    {
        let (probe, reload, poll) = (probe.clone(), reload.clone(), poll.clone());
        p.on_show = Some(Box::new(move || {
            probe();
            reload();
            poll();
        }));
    }
    {
        let (launch, start) = (launch.clone(), start.clone());
        p.start = Some(Box::new(move || {
            if start.is_sensitive() {
                launch(false, None);
            }
        }));
    }
    p.cancel = Some(Box::new(move || cancel()));
    p.refresh = Some(Box::new(move || {
        probe();
        reload();
    }));
    p
}
