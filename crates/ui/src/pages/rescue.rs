// SPDX-License-Identifier: GPL-3.0-or-later
//! Disk rescue: image a failing HDD, SSD or USB disk with the native engine.
//! The disk list shows model, serial, size and SMART health; the safety
//! checks of `drivesalvage image` run before anything is read and are shown
//! one by one; reading a disk needs an explicit approval; a stopped rescue
//! resumes from its mapfile.
//!
//! Provenance: original code over the CLI library's `image` command (GNU
//! ddrescue mapfile format, manual chapter 8) and GTK4/libadwaita.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use drivesalvage_ui::disks::{self, Disk, Level};
use drivesalvage_ui::rescue::{self, Options, Preflight};
use drivesalvage_ui::{clock, human, Update};
use gtk::glib;

use super::Page;
use crate::app::Ctx;
use crate::runner;
use crate::widgets::{self, End, JobPanel, MapView};

#[derive(Default)]
struct State {
    disks: Vec<Disk>,
    /// The chosen source: a disk node or an image file.
    source: Option<PathBuf>,
    /// The disk behind `source`, when it is one.
    disk: Option<Disk>,
    /// An earlier rescue's folder to resume (else a new folder).
    resume: Option<(PathBuf, String)>,
    job: Option<runner::Job>,
    preflight: Option<Preflight>,
    /// Bumped on every change so stale pre-check answers are dropped.
    generation: u64,
    last_folder: Option<PathBuf>,
}

fn health_badge(level: Level, text: &str) -> gtk::Label {
    let (t, class) = match level {
        Level::Good => ("SMART: good", "success"),
        Level::Warning => ("SMART: warning", "warning"),
        Level::Failing => ("SMART: failing", "error"),
        Level::Unknown => ("SMART: unknown", "dim-label"),
    };
    let l = gtk::Label::new(Some(t));
    l.add_css_class(class);
    l.add_css_class("caption-heading");
    l.set_tooltip_text(Some(text));
    l.set_valign(gtk::Align::Center);
    l
}

fn outcome_icon(o: &str) -> (&'static str, &'static str) {
    match o {
        "pass" => ("object-select-symbolic", "success"),
        "warn" => ("dialog-warning-symbolic", "warning"),
        _ => ("dialog-error-symbolic", "error"),
    }
}

pub fn page(ctx: &Ctx) -> Page {
    let (scroll, body) = widgets::page_body();
    widgets::intro(
        &body,
        "Rescue a failing disk",
        "Copies a hard disk, SSD, USB stick or memory card into an image, reading the good areas first \
         and coming back for the hard ones, with a map of what was read (GNU ddrescue format). \
         The disk is only read, never written. A stopped rescue continues where it left off.",
    );

    // Source.
    let src_group = adw::PreferencesGroup::builder()
        .title("Source")
        .description("Pick the disk to rescue. Disks the running system uses are marked.")
        .build();
    let refresh_btn = widgets::icon_button("view-refresh-symbolic", "Refresh the disk list (F5)");
    src_group.set_header_suffix(Some(&refresh_btn));
    let disk_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    disk_list.update_property(&[gtk::accessible::Property::Label("Disks")]);
    src_group.add(&disk_list);
    let file_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Image file instead")
        .subtitle("Rescue from an image file (for example a copy that has gaps)")
        .build();
    let file_btn = widgets::button("C_hoose…", None);
    file_btn.set_valign(gtk::Align::Center);
    file_row.add_suffix(&file_btn);
    file_row.set_activatable_widget(Some(&file_btn));
    let file_group = adw::PreferencesGroup::new();
    file_group.add(&file_row);
    body.append(&src_group);
    body.append(&file_group);

    // Destination.
    let s = ctx.settings();
    let dest_group = adw::PreferencesGroup::builder()
        .title("Destination")
        .description(
            "Each rescue gets its own folder with the image, its map, a case log and a work log.",
        )
        .build();
    let folder_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Rescue folder")
        .subtitle(
            s.rescue_folder
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Not chosen yet (use a different disk than the source)".into()),
        )
        .build();
    let folder_btn = widgets::button("Choose…", None);
    folder_btn.set_valign(gtk::Align::Center);
    folder_row.add_suffix(&folder_btn);
    dest_group.add(&folder_row);
    let name_row = adw::EntryRow::builder().title("Name").text("disk").build();
    dest_group.add(&name_row);
    let resume_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Resume an earlier rescue")
        .subtitle("Pick the folder of a stopped rescue to continue it")
        .build();
    let resume_btn = widgets::button("Pick…", None);
    resume_btn.set_valign(gtk::Align::Center);
    let resume_clear = widgets::icon_button("edit-clear-symbolic", "Start a new rescue instead");
    resume_clear.set_visible(false);
    resume_row.add_suffix(&resume_btn);
    resume_row.add_suffix(&resume_clear);
    dest_group.add(&resume_row);
    body.append(&dest_group);

    // Options.
    let opt_group = adw::PreferencesGroup::builder()
        .title("Options")
        .description("The defaults suit most disks.")
        .build();
    let wait = adw::SwitchRow::builder()
        .title("Wait for a disk that disconnects")
        .subtitle("USB disks often drop off the bus on a bad area. Wait for the same disk to come back (checked by model, serial and size) and go on. Needs root.")
        .active(s.wait_reconnect > 0)
        .build();
    let wait_secs = adw::SpinRow::with_range(10.0, 86_400.0, 10.0);
    wait_secs.set_title("Wait up to (seconds)");
    wait_secs.set_value(if s.wait_reconnect > 0 {
        s.wait_reconnect as f64
    } else {
        600.0
    });
    let timeout = adw::SwitchRow::builder()
        .title("Shorter read timeout")
        .subtitle("Give up on a hanging read sooner (the kernel's SCSI timeout for this disk, restored afterwards). Needs root; SATA/USB disks only.")
        .active(s.read_timeout > 0)
        .build();
    let timeout_secs = adw::SpinRow::with_range(1.0, 300.0, 1.0);
    timeout_secs.set_title("Read timeout (seconds)");
    timeout_secs.set_value(if s.read_timeout > 0 {
        f64::from(s.read_timeout)
    } else {
        10.0
    });
    let retries = adw::SpinRow::with_range(0.0, 99.0, 1.0);
    retries.set_title("Retry passes over bad sectors");
    retries
        .set_subtitle("After copying, trimming and scraping. 0 is usually best for a dying disk");
    let reverse = adw::SwitchRow::builder().title("Copy backwards").build();
    let no_scrape = adw::SwitchRow::builder()
        .title("Skip scraping")
        .subtitle("Do not read failed areas sector by sector (faster, less data)")
        .build();
    let direct = adw::SwitchRow::builder()
        .title("Direct reads (O_DIRECT)")
        .subtitle("Bypass the kernel's cache; reports bad sectors more exactly")
        .build();
    for r in [
        wait.upcast_ref::<gtk::Widget>(),
        wait_secs.upcast_ref(),
        timeout.upcast_ref(),
        timeout_secs.upcast_ref(),
        retries.upcast_ref(),
        reverse.upcast_ref(),
        no_scrape.upcast_ref(),
        direct.upcast_ref(),
    ] {
        opt_group.add(r);
    }
    body.append(&opt_group);

    // Safety.
    let safety_group = adw::PreferencesGroup::builder()
        .title("Safety checks")
        .description("The same checks as drivesalvage image on the command line. A red check stops the rescue before anything is read.")
        .build();
    let checks = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    checks.update_property(&[gtk::accessible::Property::Label("Safety checks")]);
    safety_group.add(&checks);
    let approve = adw::SwitchRow::builder()
        .title("Allow reading this disk")
        .subtitle("Required for a disk. Drivesalvage only reads it; this confirms you picked the right one.")
        .build();
    let zfs = adw::SwitchRow::builder()
        .title("Allow a ZFS pool member")
        .subtitle(
            "Only if the disk belongs to an imported ZFS pool and you know why you image it anyway",
        )
        .build();
    let placement = adw::SwitchRow::builder()
        .title("Allow an unverified destination")
        .subtitle("When the disk behind the rescue folder cannot be identified (ZFS, btrfs), the check that it is not the source cannot run")
        .build();
    let overrides = adw::PreferencesGroup::new();
    overrides.add(&approve);
    overrides.add(&zfs);
    overrides.add(&placement);
    body.append(&safety_group);
    body.append(&overrides);

    let start = widgets::button("_Start Rescue", Some("suggested-action"));
    start.add_css_class("pill");
    let open_folder = widgets::button("Open _Folder", None);
    open_folder.set_sensitive(false);
    // After a rescue: its files on the Files page.
    let browse = widgets::button("Browse the _Files", None);
    browse.set_tooltip_text(Some("See the files of the rescued image and copy them out"));
    browse.set_visible(false);
    let rescued: Rc<RefCell<Option<std::path::PathBuf>>> = Rc::default();
    {
        let (ctx, rescued) = (ctx.clone(), rescued.clone());
        browse.connect_clicked(move |_| {
            if let Some(i) = rescued.borrow().clone() {
                ctx.open_with("files", Some(&i));
            }
        });
    }
    body.append(&widgets::button_row(&[&start, &open_folder, &browse]));
    let panel = JobPanel::new();
    body.append(&panel.root);
    let map = MapView::new("Disk map (512-byte sectors)");
    map.root.set_visible(false);
    body.append(&map.root);

    let state = Rc::new(RefCell::new(State::default()));

    // The options as they stand.
    let options = {
        let (
            ctx,
            state,
            name_row,
            wait,
            wait_secs,
            timeout,
            timeout_secs,
            retries,
            reverse,
            no_scrape,
            direct,
            approve,
            zfs,
            placement,
        ) = (
            ctx.clone(),
            state.clone(),
            name_row.clone(),
            wait.clone(),
            wait_secs.clone(),
            timeout.clone(),
            timeout_secs.clone(),
            retries.clone(),
            reverse.clone(),
            no_scrape.clone(),
            direct.clone(),
            approve.clone(),
            zfs.clone(),
            placement.clone(),
        );
        move || -> Option<Options> {
            let s = state.borrow();
            let source = s.source.clone()?;
            let (folder, name) = match &s.resume {
                Some((f, n)) => (f.clone(), n.clone()),
                None => {
                    let base = ctx.settings().rescue_folder?;
                    let name = engine_name(&name_row.text());
                    let stamp = clock::date(&clock::now());
                    (base.join(format!("{name}-{stamp}")), name)
                }
            };
            let mut o = Options::new(&source, &folder, &name);
            o.allow_device = approve.is_active();
            o.allow_zfs_member = zfs.is_active();
            o.allow_unverified_placement = placement.is_active();
            o.wait_reconnect = wait.is_active().then(|| wait_secs.value() as u64);
            o.read_timeout = timeout.is_active().then(|| timeout_secs.value() as u32);
            o.retry_passes = (retries.value() > 0.0).then(|| retries.value() as i32);
            o.reverse = reverse.is_active();
            o.no_scrape = no_scrape.is_active();
            o.idirect = direct.is_active();
            Some(o)
        }
    };
    let options = Rc::new(options);

    let refresh = {
        let (state, start, approve, wait_secs, timeout_secs, wait, timeout, folder_btn, resume_btn) = (
            state.clone(),
            start.clone(),
            approve.clone(),
            wait_secs.clone(),
            timeout_secs.clone(),
            wait.clone(),
            timeout.clone(),
            folder_btn.clone(),
            resume_btn.clone(),
        );
        let options = options.clone();
        move || {
            let s = state.borrow();
            let running = s.job.is_some();
            let is_disk = s.disk.is_some();
            approve.set_visible(is_disk);
            wait_secs.set_sensitive(wait.is_active());
            timeout_secs.set_sensitive(timeout.is_active());
            let ok = !running
                && options().is_some()
                && s.preflight.as_ref().is_some_and(|p| !p.refused)
                && (!is_disk || approve.is_active());
            start.set_sensitive(ok);
            start.set_tooltip_text(Some(if running {
                "A rescue is running"
            } else if s.source.is_none() {
                "Pick a disk or an image file"
            } else if options().is_none() {
                "Choose a rescue folder"
            } else if is_disk && !approve.is_active() {
                "Allow reading this disk first"
            } else if s.preflight.as_ref().is_none_or(|p| p.refused) {
                "A safety check refuses this rescue"
            } else {
                "Start the rescue (Ctrl+Return)"
            }));
            folder_btn.set_sensitive(!running);
            resume_btn.set_sensitive(!running);
        }
    };
    let refresh = Rc::new(refresh);

    // Run the pre-checks (on a worker) after every change, shortly after it.
    let recheck = {
        let (state, checks, refresh) = (state.clone(), checks.clone(), refresh.clone());
        let options = options.clone();
        move || {
            let gen = {
                let mut s = state.borrow_mut();
                s.generation += 1;
                s.preflight = None;
                s.generation
            };
            refresh();
            let Some(o) = options() else {
                while let Some(c) = checks.first_child() {
                    checks.remove(&c);
                }
                let row = adw::ActionRow::builder()
                    .use_markup(false)
                    .title("Pick a source and a rescue folder to run the checks")
                    .build();
                checks.append(&row);
                return;
            };
            let (state, checks, refresh) = (state.clone(), checks.clone(), refresh.clone());
            glib::timeout_add_local_once(Duration::from_millis(300), move || {
                if state.borrow().generation != gen {
                    return;
                }
                runner::background(
                    move || rescue::preflight(&o),
                    move |r| {
                        let mut s = state.borrow_mut();
                        if s.generation != gen {
                            return;
                        }
                        while let Some(c) = checks.first_child() {
                            checks.remove(&c);
                        }
                        match r {
                            Ok(p) => {
                                if p.resume {
                                    let row = adw::ActionRow::builder()
            .use_markup(false)
                                        .title("Resume")
                                        .subtitle("An image and map exist here: the rescue continues where it stopped")
                                        .build();
                                    row.add_prefix(&gtk::Image::from_icon_name(
                                        "media-playlist-repeat-symbolic",
                                    ));
                                    checks.append(&row);
                                }
                                for c in &p.checks {
                                    let row = adw::ActionRow::builder()
                                        .use_markup(false)
                                        .title(c.name.replace('-', " "))
                                        .subtitle(&c.detail)
                                        .subtitle_selectable(true)
                                        .build();
                                    let (icon, class) = outcome_icon(&c.outcome);
                                    let img = gtk::Image::from_icon_name(icon);
                                    img.add_css_class(class);
                                    img.update_property(&[gtk::accessible::Property::Label(
                                        &c.outcome,
                                    )]);
                                    row.add_prefix(&img);
                                    checks.append(&row);
                                }
                                for n in &p.notes {
                                    checks.append(
                                        &adw::ActionRow::builder()
                                            .use_markup(false)
                                            .title("Note")
                                            .subtitle(n)
                                            .build(),
                                    );
                                }
                                s.preflight = Some(p);
                            }
                            Err(e) => {
                                let row = adw::ActionRow::builder()
                                    .use_markup(false)
                                    .title("The checks could not run")
                                    .subtitle(&e)
                                    .build();
                                checks.append(&row);
                            }
                        }
                        drop(s);
                        refresh();
                    },
                );
            });
        }
    };
    let recheck = Rc::new(recheck);

    // Disk list (sysfs read on a worker; SMART per disk on workers).
    let select_source = {
        let (state, recheck, name_row) = (state.clone(), recheck.clone(), name_row.clone());
        move |source: PathBuf, disk: Option<Disk>| {
            // Set the name after the state borrow ends: set_text emits
            // `changed`, which runs recheck (and borrows the state again).
            let name = match &disk {
                Some(d) => Some(format!(
                    "{} {}",
                    d.model.trim(),
                    d.serial.clone().unwrap_or_default()
                )),
                None => source.file_stem().map(|s| s.to_string_lossy().into_owned()),
            };
            {
                let mut s = state.borrow_mut();
                s.source = Some(source);
                s.disk = disk;
            }
            if let Some(n) = name {
                name_row.set_text(&engine_name(&n));
            }
            recheck();
        }
    };
    let select_source = Rc::new(select_source);
    let load_disks = {
        let (state, disk_list, select_source) =
            (state.clone(), disk_list.clone(), select_source.clone());
        move || {
            let (state, disk_list, select_source) =
                (state.clone(), disk_list.clone(), select_source.clone());
            runner::background(disks::list, move |list| {
                while let Some(c) = disk_list.first_child() {
                    disk_list.remove(&c);
                }
                if list.is_empty() {
                    disk_list.append(
                        &adw::ActionRow::builder()
                            .use_markup(false)
                            .title("No disks found")
                            .build(),
                    );
                }
                let mut group: Option<gtk::CheckButton> = None;
                let selected = state.borrow().source.clone();
                for d in &list {
                    let mut sub = vec![d.kind().to_owned(), d.bus.name().to_owned()];
                    if let Some(sn) = &d.serial {
                        sub.push(format!("serial {sn}"));
                    }
                    if d.system {
                        sub.push("used by the running system".into());
                    } else if !d.mounts.is_empty() {
                        sub.push(format!("mounted at {}", d.mounts.join(", ")));
                    }
                    let row = adw::ActionRow::builder()
                        .use_markup(false)
                        .title(d.title())
                        .subtitle(sub.join(" · "))
                        .build();
                    let check = gtk::CheckButton::new();
                    check.set_group(group.as_ref());
                    if group.is_none() {
                        group = Some(check.clone());
                    }
                    check.set_active(selected.as_ref() == Some(&d.node));
                    check.update_property(&[gtk::accessible::Property::Label(&d.title())]);
                    row.add_prefix(&check);
                    row.set_activatable_widget(Some(&check));
                    let icon = gtk::Image::from_icon_name(if d.bus == disks::Bus::Usb {
                        "drive-removable-media-symbolic"
                    } else {
                        "drive-harddisk-symbolic"
                    });
                    row.add_prefix(&icon);
                    if d.system {
                        let w = gtk::Image::from_icon_name("dialog-warning-symbolic");
                        w.add_css_class("warning");
                        w.set_tooltip_text(Some("The running system uses this disk"));
                        row.add_suffix(&w);
                    }
                    let badge_slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                    badge_slot.append(
                        &gtk::Spinner::builder()
                            .spinning(true)
                            .tooltip_text("Reading SMART…")
                            .build(),
                    );
                    row.add_suffix(&badge_slot);
                    let node = d.node.clone();
                    runner::background(
                        move || disks::smart(&node),
                        move |(h, _)| {
                            while let Some(c) = badge_slot.first_child() {
                                badge_slot.remove(&c);
                            }
                            badge_slot.append(&health_badge(h.level, &h.text));
                        },
                    );
                    let (d2, select_source) = (d.clone(), select_source.clone());
                    check.connect_toggled(move |c| {
                        if c.is_active() {
                            select_source(d2.node.clone(), Some(d2.clone()));
                        }
                    });
                    disk_list.append(&row);
                }
                state.borrow_mut().disks = list;
            });
        }
    };
    let load_disks = Rc::new(load_disks);
    load_disks();
    // Diagnose's next step: select its disk as the source.
    {
        let (select_source, load_disks) = (select_source.clone(), load_disks.clone());
        ctx.on_open_with("rescue", move |p| {
            let (p, select_source, load_disks) =
                (p.to_path_buf(), select_source.clone(), load_disks.clone());
            runner::background(disks::list, move |list| {
                if let Some(d) = list.into_iter().find(|d| d.node == p) {
                    select_source(d.node.clone(), Some(d));
                }
                load_disks();
            });
        });
    }
    {
        let load_disks = load_disks.clone();
        refresh_btn.connect_clicked(move |_| load_disks());
    }
    {
        let (ctx2, select_source, file_row) =
            (ctx.clone(), select_source.clone(), file_row.clone());
        file_btn.connect_clicked(move |_| {
            let (select_source, file_row) = (select_source.clone(), file_row.clone());
            widgets::choose_file(&ctx2.window, "Rescue from an image file", &[], move |p| {
                file_row.set_subtitle(&p.display().to_string());
                select_source(p, None);
            });
        });
    }
    {
        let (ctx2, folder_row, recheck) = (ctx.clone(), folder_row.clone(), recheck.clone());
        folder_btn.connect_clicked(move |_| {
            let (ctx3, folder_row, recheck) = (ctx2.clone(), folder_row.clone(), recheck.clone());
            widgets::choose_folder(&ctx2.window, "Where to keep rescues", move |p| {
                folder_row.set_subtitle(&p.display().to_string());
                ctx3.update_settings(|s| s.rescue_folder = Some(p));
                recheck();
            });
        });
    }
    {
        let (ctx2, state, resume_row, resume_clear, recheck) = (
            ctx.clone(),
            state.clone(),
            resume_row.clone(),
            resume_clear.clone(),
            recheck.clone(),
        );
        resume_btn.connect_clicked(move |_| {
            let (ctx3, state, resume_row, resume_clear, recheck) = (
                ctx2.clone(),
                state.clone(),
                resume_row.clone(),
                resume_clear.clone(),
                recheck.clone(),
            );
            widgets::choose_folder(&ctx2.window, "Folder of the rescue to resume", move |dir| {
                let (ctx4, state, resume_row, resume_clear, recheck) = (
                    ctx3.clone(),
                    state.clone(),
                    resume_row.clone(),
                    resume_clear.clone(),
                    recheck.clone(),
                );
                let d2 = dir.clone();
                // Looking for the map is file I/O: on a worker.
                runner::background(
                    move || {
                        std::fs::read_dir(&d2).ok().and_then(|rd| {
                            rd.flatten().find_map(|e| {
                                let n = e.file_name().to_string_lossy().into_owned();
                                n.strip_suffix(".map").map(str::to_owned)
                            })
                        })
                    },
                    move |name| match name {
                        Some(n) => {
                            resume_row.set_subtitle(&format!("{} ({n})", dir.display()));
                            resume_clear.set_visible(true);
                            state.borrow_mut().resume = Some((dir, n));
                            recheck();
                        }
                        None => ctx4.toast("No rescue map (.map) in that folder"),
                    },
                );
            });
        });
    }
    {
        let (state, resume_row, recheck) = (state.clone(), resume_row.clone(), recheck.clone());
        resume_clear.connect_clicked(move |b| {
            state.borrow_mut().resume = None;
            resume_row.set_subtitle("Pick the folder of a stopped rescue to continue it");
            b.set_visible(false);
            recheck();
        });
    }
    for sw in [
        &approve, &zfs, &placement, &wait, &timeout, &reverse, &no_scrape, &direct,
    ] {
        let recheck = recheck.clone();
        sw.connect_active_notify(move |_| recheck());
    }
    for sp in [&wait_secs, &timeout_secs, &retries] {
        let refresh = refresh.clone();
        sp.connect_value_notify(move |_| refresh());
    }
    {
        let recheck = recheck.clone();
        name_row.connect_changed(move |_| recheck());
    }
    {
        let (wait, wait_secs, timeout, timeout_secs) = (
            wait.clone(),
            wait_secs.clone(),
            timeout.clone(),
            timeout_secs.clone(),
        );
        ctx.on_settings_changed(move |s| {
            if s.wait_reconnect > 0 {
                wait_secs.set_value(s.wait_reconnect as f64);
            }
            if wait.is_active() != (s.wait_reconnect > 0) {
                wait.set_active(s.wait_reconnect > 0);
            }
            if s.read_timeout > 0 {
                timeout_secs.set_value(f64::from(s.read_timeout));
            }
            if timeout.is_active() != (s.read_timeout > 0) {
                timeout.set_active(s.read_timeout > 0);
            }
        });
    }
    recheck();
    // DRIVESALVAGE_UI_RESCUE_SOURCE picks an image file at start (screenshots).
    if let Some(p) = std::env::var_os("DRIVESALVAGE_UI_RESCUE_SOURCE") {
        let p = PathBuf::from(p);
        file_row.set_subtitle(&p.display().to_string());
        select_source(p, None);
    }

    let start_job = {
        let (ctx, state, panel, map, refresh, open_folder) = (
            ctx.clone(),
            state.clone(),
            panel.clone(),
            map.clone(),
            refresh.clone(),
            open_folder.clone(),
        );
        let options = options.clone();
        let start = start.clone();
        move || {
            if !start.is_sensitive() {
                return;
            }
            let Some(o) = options() else { return };
            panel.start("Starting the rescue…");
            map.root.set_visible(true);
            map.set(None);
            let folder = o.folder.clone();
            state.borrow_mut().last_folder = Some(folder.clone());
            let (panel2, map2) = (panel.clone(), map.clone());
            let (panel3, state2, refresh2, open_folder2, ctx2) = (
                panel.clone(),
                state.clone(),
                refresh.clone(),
                open_folder.clone(),
                ctx.clone(),
            );
            let (browse2, rescued2) = (browse.clone(), rescued.clone());
            browse.set_visible(false);
            let job = runner::job(
                &ctx,
                "Disk rescue",
                move |stop, update| rescue::run(&o, stop, update),
                move |u| match u {
                    Update::Step(s) => panel2.step(&s),
                    Update::Fraction(Some(f), t) => panel2.fraction(f, &t),
                    Update::Fraction(None, t) => panel2.busy(&t),
                    Update::MapReset(m) => map2.set(Some(*m)),
                    Update::Map(d) => map2.apply(&d),
                    Update::Progress { .. } | Update::Audio(_) => {}
                },
                move |r| {
                    state2.borrow_mut().job = None;
                    open_folder2.set_sensitive(true);
                    refresh2();
                    match r {
                        Ok(o) => {
                            panel3.finish(
                                match o.end.as_str() {
                                    "finished" if o.bad == 0 => End::Clean,
                                    "finished" => End::Damaged,
                                    _ => End::Stopped,
                                },
                                &o.verdict,
                            );
                            let mut lines = vec![match o.image.parent() {
                                Some(d) => format!("Saved in {}", d.display()),
                                None => String::new(),
                            }];
                            lines.extend(o.notes.iter().cloned());
                            panel3.step(lines.join("\n").trim());
                            if o.image.is_file() {
                                *rescued2.borrow_mut() = Some(o.image.clone());
                                browse2.set_visible(true);
                            }
                            o.verdict.clone()
                        }
                        Err(e) => {
                            let e = human::error(e);
                            panel3.finish(End::Stopped, &e);
                            let _ = &ctx2;
                            e
                        }
                    }
                },
            );
            state.borrow_mut().job = Some(job);
            refresh();
        }
    };
    let start_job = Rc::new(start_job);
    {
        let start_job = start_job.clone();
        start.connect_clicked(move |_| start_job());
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
    {
        let (ctx2, state) = (ctx.clone(), state.clone());
        open_folder.connect_clicked(move |_| {
            if let Some(f) = &state.borrow().last_folder {
                widgets::open_path(&ctx2, f);
            }
        });
    }

    let mut p = Page::new("rescue", "Disk rescue", "drive-harddisk-symbolic", scroll);
    p.start = Some(Box::new(move || start_job()));
    p.cancel = Some(Box::new(move || cancel()));
    p.refresh = Some(Box::new(move || load_disks()));
    p
}

/// A file-name-safe job name.
fn engine_name(s: &str) -> String {
    let s = drivesalvage_ui::safe_label(s.trim());
    let s = s.trim_matches('_').to_owned();
    if s.is_empty() {
        "disk".into()
    } else {
        s
    }
}
