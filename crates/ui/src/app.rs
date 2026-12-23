// SPDX-License-Identifier: GPL-3.0-or-later
//! The window: an adaptive sidebar of pages (AdwNavigationSplitView), toasts,
//! the primary menu, keyboard shortcuts, the about dialog, desktop
//! notifications and the guard that keeps a running job from being closed.
//!
//! Provenance: original code over GTK4 and libadwaita (through the gtk4-rs and
//! libadwaita-rs bindings).

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::settings::{self, Scheme, Settings};
use drivesalvage_appcore::task;
use gtk::{gio, glib};

use crate::pages::{self, Page};

pub const APP_ID: &str = "org.drivesalvage.Backup";

/// What every page can reach: the window, toasts, settings, the job count.
pub struct App {
    pub app: adw::Application,
    pub window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    settings: RefCell<Settings>,
    running: task::Running,
    /// Called after the settings change (pages refresh their defaults).
    settings_changed: RefCell<Vec<SettingsHook>>,
    /// Switch to a page by id.
    show_page: RefCell<Option<PageSwitch>>,
    /// Pages that can start from a given device (Diagnose's next step).
    open_with: RefCell<Vec<(&'static str, OpenWith)>>,
}

type OpenWith = Box<dyn Fn(&std::path::Path)>;

type SettingsHook = Box<dyn Fn(&Settings)>;
type PageSwitch = Box<dyn Fn(&str)>;

pub type Ctx = Rc<App>;

impl App {
    pub fn toast(&self, text: &str) {
        let t = adw::Toast::new(text);
        t.set_timeout(5);
        self.toasts.add_toast(t);
    }

    /// A copy of the current settings.
    pub fn settings(&self) -> Settings {
        self.settings.borrow().clone()
    }

    /// Change and save the settings; tell the pages.
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        let s = {
            let mut s = self.settings.borrow_mut();
            f(&mut s);
            s.clone()
        };
        apply_scheme(s.scheme);
        let path = settings::path();
        let s2 = s.clone();
        // Saving is file I/O: on a worker.
        crate::runner::background(move || s2.save(&path), {
            let window = self.window.clone();
            move |r: Result<(), String>| {
                if let Err(e) = r {
                    show_error(&window, "Settings not saved", &e);
                }
            }
        });
        for f in self.settings_changed.borrow().iter() {
            f(&s);
        }
    }

    pub fn on_settings_changed(&self, f: impl Fn(&Settings) + 'static) {
        self.settings_changed.borrow_mut().push(Box::new(f));
    }

    pub fn show_page(&self, id: &str) {
        if let Some(f) = self.show_page.borrow().as_ref() {
            f(id);
        }
    }

    /// Let page `id` be opened with a device preselected.
    pub fn on_open_with(&self, id: &'static str, f: impl Fn(&std::path::Path) + 'static) {
        self.open_with.borrow_mut().push((id, Box::new(f)));
    }

    /// Show page `id`, with `device` preselected when given.
    pub fn open_with(&self, id: &str, device: Option<&std::path::Path>) {
        self.show_page(id);
        if let Some(d) = device {
            for (i, f) in self.open_with.borrow().iter() {
                if *i == id {
                    f(d);
                }
            }
        }
    }

    pub fn job_started(&self) {
        self.running.started();
    }

    /// A job ended: toast, and a desktop notification when enabled.
    pub fn job_finished(&self, title: &str, summary: &str, ok: bool) {
        self.running.finished();
        let head = task::end_heading(title, ok);
        self.toast(&head);
        if self.settings.borrow().notify {
            let n = gio::Notification::new(&head);
            if !summary.is_empty() {
                n.set_body(Some(summary));
            }
            self.app.send_notification(Some("drivesalvage-job"), &n);
        }
    }

    pub fn busy(&self) -> bool {
        self.running.busy()
    }
}

fn apply_scheme(s: Scheme) {
    adw::StyleManager::default().set_color_scheme(match s {
        Scheme::System => adw::ColorScheme::Default,
        Scheme::Light => adw::ColorScheme::ForceLight,
        Scheme::Dark => adw::ColorScheme::ForceDark,
    });
}

/// A modal error with a heading and the human message.
pub fn show_error(window: &impl IsA<gtk::Widget>, heading: &str, body: &str) {
    let d = adw::AlertDialog::new(
        Some(heading),
        Some(&drivesalvage_appcore::human::error(body)),
    );
    d.add_response("close", "Close");
    d.present(Some(window));
}

/// Shown at start (stderr) and in About.
pub const DEPRECATED: &str =
    "the GTK app is deprecated and will be removed after 1.0.0-rc3; use drivesalvage-gui";

fn about(window: &adw::ApplicationWindow) {
    let d = adw::AboutDialog::builder()
        .application_name("Drivesalvage")
        .application_icon(APP_ID)
        .version(drivesalvage::version_line())
        .developer_name("The drivesalvage contributors")
        .license_type(gtk::License::Gpl30)
        .comments(
            "Back up discs, rescue failing disks and work with disc images. \
             Read-only by default; every job keeps a work log.\n\n\
             This GTK app is deprecated and will be removed after 1.0.0-rc3; \
             use drivesalvage-gui.",
        )
        .build();
    d.present(Some(window));
}

const SHORTCUTS_UI: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<interface>
  <object class="GtkShortcutsWindow" id="shortcuts">
    <property name="modal">1</property>
    <child>
      <object class="GtkShortcutsSection">
        <property name="section-name">main</property>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">Pages</property>
            <child><object class="GtkShortcutsShortcut"><property name="title">The first nine pages in sidebar order</property><property name="accelerator">&lt;Ctrl&gt;1 &lt;Ctrl&gt;9</property></object></child>
            <child><object class="GtkShortcutsShortcut"><property name="title">Settings</property><property name="accelerator">&lt;Ctrl&gt;comma</property></object></child>
            <child><object class="GtkShortcutsShortcut"><property name="title">Open an image</property><property name="accelerator">&lt;Ctrl&gt;o</property></object></child>
          </object>
        </child>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">Jobs</property>
            <child><object class="GtkShortcutsShortcut"><property name="title">Start the page's job</property><property name="accelerator">&lt;Ctrl&gt;Return</property></object></child>
            <child><object class="GtkShortcutsShortcut"><property name="title">Cancel the page's job</property><property name="accelerator">&lt;Ctrl&gt;period</property></object></child>
            <child><object class="GtkShortcutsShortcut"><property name="title">Refresh drives and lists</property><property name="accelerator">F5</property></object></child>
          </object>
        </child>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">General</property>
            <child><object class="GtkShortcutsShortcut"><property name="title">Keyboard shortcuts</property><property name="accelerator">&lt;Ctrl&gt;question</property></object></child>
            <child><object class="GtkShortcutsShortcut"><property name="title">Main menu</property><property name="accelerator">F10</property></object></child>
            <child><object class="GtkShortcutsShortcut"><property name="title">Quit</property><property name="accelerator">&lt;Ctrl&gt;q</property></object></child>
          </object>
        </child>
      </object>
    </child>
  </object>
</interface>"#;

fn build(app: &adw::Application) {
    let settings = Settings::load(&settings::path());
    apply_scheme(settings.scheme);
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Drivesalvage")
        .default_width(1000)
        .default_height(760)
        .width_request(360)
        .height_request(400)
        .build();
    if let Some((w, h)) = std::env::var("DRIVESALVAGE_UI_SIZE")
        .ok()
        .and_then(|v| {
            v.split_once('x')
                .map(|(w, h)| (w.parse().ok(), h.parse().ok()))
        })
        .and_then(|(w, h)| w.zip(h))
    {
        window.set_default_size(w, h);
    }
    let toasts = adw::ToastOverlay::new();
    let ctx: Ctx = Rc::new(App {
        app: app.clone(),
        window: window.clone(),
        toasts: toasts.clone(),
        settings: RefCell::new(settings),
        running: task::Running::default(),
        settings_changed: RefCell::new(Vec::new()),
        show_page: RefCell::new(None),
        open_with: RefCell::new(Vec::new()),
    });

    let pages: Rc<Vec<Page>> = Rc::new(pages::all(&ctx));
    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .vhomogeneous(false)
        .build();
    for p in pages.iter() {
        stack.add_named(&p.widget, Some(p.id));
    }

    // Sidebar.
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(["navigation-sidebar"])
        .build();
    list.update_property(&[gtk::accessible::Property::Label("Pages")]);
    for p in pages.iter() {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.set_margin_top(6);
        row.set_margin_bottom(6);
        row.append(&gtk::Image::from_icon_name(p.icon));
        let l = gtk::Label::new(Some(p.title));
        l.set_xalign(0.0);
        row.append(&l);
        list.append(&row);
    }
    let menu = gio::Menu::new();
    menu.append(Some("_Settings"), Some("win.show-settings"));
    menu.append(Some("_Keyboard Shortcuts"), Some("win.shortcuts"));
    menu.append(Some("_About Drivesalvage"), Some("app.about"));
    menu.append(Some("_Quit"), Some("app.quit"));
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .primary(true)
        .tooltip_text("Main menu")
        .build();
    menu_button.update_property(&[gtk::accessible::Property::Label("Main menu")]);
    let side_header = adw::HeaderBar::new();
    side_header.pack_end(&menu_button);
    let side_view = adw::ToolbarView::new();
    side_view.add_top_bar(&side_header);
    side_view.set_content(Some(
        &gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build(),
    ));
    let sidebar = adw::NavigationPage::new(&side_view, "Drivesalvage");

    // Content.
    let content_header = adw::HeaderBar::new();
    let content_view = adw::ToolbarView::new();
    content_view.add_top_bar(&content_header);
    content_view.add_top_bar(&stall_banner());
    toasts.set_child(Some(&stack));
    content_view.set_content(Some(&toasts));
    let content = adw::NavigationPage::new(&content_view, pages[0].title);
    content.set_tag(Some("content"));

    let split = adw::NavigationSplitView::new();
    split.set_sidebar(Some(&sidebar));
    split.set_content(Some(&content));
    split.set_min_sidebar_width(200.0);
    split.set_max_sidebar_width(260.0);
    window.set_content(Some(&split));
    let bp = adw::Breakpoint::new(
        adw::BreakpointCondition::parse("max-width: 640sp").expect("valid breakpoint"),
    );
    bp.add_setter(&split, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(bp);

    let select = {
        let (pages, stack, content, split) =
            (pages.clone(), stack.clone(), content.clone(), split.clone());
        move |i: usize| {
            if let Some(p) = pages.get(i) {
                stack.set_visible_child_name(p.id);
                content.set_title(p.title);
                split.set_show_content(true);
                if let Some(f) = &p.on_show {
                    f();
                }
            }
        }
    };
    {
        let select = select.clone();
        list.connect_row_selected(move |_, row| {
            if let Some(r) = row {
                select(r.index() as usize);
            }
        });
    }
    {
        let (pages, list) = (pages.clone(), list.clone());
        *ctx.show_page.borrow_mut() = Some(Box::new(move |id| {
            if let Some(i) = pages.iter().position(|p| p.id == id) {
                list.select_row(list.row_at_index(i as i32).as_ref());
            }
        }));
    }

    // Actions and shortcuts.
    let win_actions = gio::SimpleActionGroup::new();
    for (i, p) in pages.iter().enumerate() {
        let a = gio::SimpleAction::new(&format!("show-{}", p.id), None);
        let ctx2 = ctx.clone();
        let id = p.id;
        a.connect_activate(move |_, _| ctx2.show_page(id));
        win_actions.add_action(&a);
        if i < 9 && p.id != "settings" {
            app.set_accels_for_action(
                &format!("win.show-{}", p.id),
                &[&format!("<Ctrl>{}", i + 1)],
            );
        }
    }
    app.set_accels_for_action("win.show-settings", &["<Ctrl>comma"]);
    let visible_page = {
        let (pages, stack) = (pages.clone(), stack.clone());
        move || {
            let name = stack.visible_child_name()?;
            pages.iter().position(|p| p.id == name.as_str())
        }
    };
    for (name, accel) in [
        ("start", "<Ctrl>Return"),
        ("cancel", "<Ctrl>period"),
        ("refresh", "F5"),
    ] {
        let a = gio::SimpleAction::new(name, None);
        let (pages, visible_page) = (pages.clone(), visible_page.clone());
        a.connect_activate(move |_, _| {
            let Some(i) = visible_page() else { return };
            let p = &pages[i];
            let f = match name {
                "start" => &p.start,
                "cancel" => &p.cancel,
                _ => &p.refresh,
            };
            if let Some(f) = f {
                f();
            }
        });
        win_actions.add_action(&a);
        app.set_accels_for_action(&format!("win.{name}"), &[accel]);
    }
    {
        let a = gio::SimpleAction::new("open-image", None);
        let pages = pages.clone();
        let ctx2 = ctx.clone();
        a.connect_activate(move |_, _| {
            ctx2.show_page("images");
            if let Some(f) = pages
                .iter()
                .find(|p| p.id == "images")
                .and_then(|p| p.start.as_ref())
            {
                f();
            }
        });
        win_actions.add_action(&a);
        app.set_accels_for_action("win.open-image", &["<Ctrl>o"]);
    }
    {
        let a = gio::SimpleAction::new("shortcuts", None);
        let window2 = window.clone();
        a.connect_activate(move |_, _| {
            let b = gtk::Builder::from_string(SHORTCUTS_UI);
            if let Some(w) = b.object::<gtk::ShortcutsWindow>("shortcuts") {
                w.set_transient_for(Some(&window2));
                w.present();
            }
        });
        win_actions.add_action(&a);
        app.set_accels_for_action("win.shortcuts", &["<Ctrl>question"]);
    }
    window.insert_action_group("win", Some(&win_actions));

    // Closing while a job runs would leave it half done.
    {
        let ctx2 = ctx.clone();
        window.connect_close_request(move |w| {
            if !ctx2.busy() {
                return glib::Propagation::Proceed;
            }
            let d = adw::AlertDialog::new(
                Some("A job is still running"),
                Some(
                    "Cancel it on its page and wait until it has stopped, then close. \
                     Reads that were cancelled can be resumed later.",
                ),
            );
            d.add_response("ok", "Keep Running");
            d.present(Some(w));
            glib::Propagation::Stop
        });
    }

    // Start page: DRIVESALVAGE_UI_PAGE picks one (used for screenshots).
    let start = std::env::var("DRIVESALVAGE_UI_PAGE").unwrap_or_default();
    let first = pages.iter().position(|p| p.id == start).unwrap_or(0);
    list.select_row(list.row_at_index(first as i32).as_ref());
    if std::env::var_os("DRIVESALVAGE_UI_PAGE").is_some() {
        split.set_show_content(true);
    }
    window.present();
    // Test hook: DRIVESALVAGE_UI_ACTIONS="MS:ACTION,..." activates actions
    // (as a key press would) after MS milliseconds, e.g. "1500:win.start".
    if let Ok(list) = std::env::var("DRIVESALVAGE_UI_ACTIONS") {
        for item in list.split(',').filter(|s| !s.is_empty()) {
            let Some((ms, action)) = item.split_once(':') else {
                continue;
            };
            let (ms, action) = (ms.parse().unwrap_or(1000), action.to_owned());
            let window = window.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(ms), move || {
                if let Err(e) = WidgetExt::activate_action(&window, &action, None) {
                    eprintln!("action {action}: {e}");
                }
            });
        }
    }
    if let Some(path) = std::env::var_os("DRIVESALVAGE_UI_SCREENSHOT") {
        screenshot_later(&window, path.into());
    }
}

/// Test hook: save the window as PNG after DRIVESALVAGE_UI_SHOT_DELAY ms
/// (default 3000), then quit. Used with a headless compositor, never the
/// user's display (scripts/ui-screenshots.sh).
fn screenshot_later(window: &adw::ApplicationWindow, path: std::path::PathBuf) {
    let delay = std::env::var("DRIVESALVAGE_UI_SHOT_DELAY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);
    let window = window.clone();
    glib::timeout_add_local_once(std::time::Duration::from_millis(delay), move || {
        let (w, h) = (window.width(), window.height());
        let paintable = gtk::WidgetPaintable::new(Some(&window));
        let snap = gtk::Snapshot::new();
        paintable.snapshot(&snap, f64::from(w), f64::from(h));
        let saved = snap.to_node().zip(window.renderer()).map(|(node, r)| {
            let rect = gtk::graphene::Rect::new(0.0, 0.0, w as f32, h as f32);
            r.render_texture(&node, Some(&rect)).save_to_png(&path)
        });
        match saved {
            Some(Ok(())) => eprintln!("screenshot: {}", path.display()),
            Some(Err(e)) => eprintln!("screenshot failed: {e}"),
            None => eprintln!("screenshot failed: nothing rendered"),
        }
        if let Some(app) = window.application() {
            app.quit();
        }
    });
}

pub fn run() -> glib::ExitCode {
    let mut flags = gio::ApplicationFlags::empty();
    // Screenshot runs must never hand over to a running instance.
    if std::env::var_os("DRIVESALVAGE_UI_SCREENSHOT").is_some() {
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(flags)
        .build();
    app.connect_activate(build);
    let quit = gio::SimpleAction::new("quit", None);
    {
        let app2 = app.clone();
        quit.connect_activate(move |_, _| {
            if let Some(w) = app2.active_window() {
                w.close();
            }
        });
    }
    app.add_action(&quit);
    app.set_accels_for_action("app.quit", &["<Ctrl>q"]);
    let about_action = gio::SimpleAction::new("about", None);
    {
        let app2 = app.clone();
        about_action.connect_activate(move |_, _| {
            if let Some(w) = app2
                .active_window()
                .and_then(|w| w.downcast::<adw::ApplicationWindow>().ok())
            {
                about(&w);
            }
        });
    }
    app.add_action(&about_action);
    app.run_with_args::<&str>(&[])
}

/// A banner shown while a drive does not answer (drivesalvage::stall): the
/// message with the time so far, and a button that stops waiting for it.
fn stall_banner() -> adw::Banner {
    let banner = adw::Banner::new("");
    banner.set_use_markup(false);
    banner.set_button_label(Some("Stop waiting"));
    banner.set_revealed(false);
    banner.connect_button_clicked(|_| drivesalvage::stall::request_stop());
    let b = banner.clone();
    glib::timeout_add_seconds_local(1, move || {
        match drivesalvage::stall::current_message() {
            Some(m) => {
                b.set_title(&m);
                b.set_revealed(true);
            }
            None => {
                b.set_revealed(false);
                // The stop request ends with the stall it was for.
                drivesalvage::stall::clear_stop();
            }
        }
        glib::ControlFlow::Continue
    });
    banner
}
