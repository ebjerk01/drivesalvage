// SPDX-License-Identifier: GPL-3.0-or-later
//! Settings glue: the app's [`crate::settings::Settings`] and
//! [`crate::prefs::Prefs`] to `SettingsState`. A change is applied by key,
//! saved at once and handed to the pages that keep a copy (Disc backup,
//! Audio CD, Disc library, Disk rescue) when they are not busy. Alerts and
//! the background service are asked on worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use drivesalvage_appcore::alerts::SECURITY;
use drivesalvage_appcore::ecc::REDUNDANCY;
use slint::{ComponentHandle, SharedString};

use super::kit_b::{choose, strings, Pick};
use super::{background, ss, tone};
use crate::app::App;
use crate::prefs::{self, Prefs, Service};
use crate::ui::{AppWindow, SettingsState, Theme};

/// The page's dialogs use ids 90 to 99 ([`answer`]).
pub const ASK_STOP: u32 = 90;

#[derive(Default)]
pub struct View {
    pub state: RefCell<Prefs>,
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app)
        }
    }
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<SettingsState>();
    s.set_schemes(strings(prefs::SCHEMES.iter().map(|(t, _)| t.to_string())));
    s.set_redundancies(strings(REDUNDANCY.iter().map(|(_, t, _)| t.to_string())));
    s.set_securities(strings(SECURITY.iter().map(|(t, _)| t.to_string())));
    s.set_language_text(ss(prefs::LANGUAGE_SLOT));
    let (badge, t, text) = prefs::helper_slot(prefs::installed_helper());
    s.set_helper_badge(ss(badge));
    s.set_helper_tone(tone(t));
    s.set_helper_text(ss(text));
    let w = Rc::downgrade(app);
    s.on_set_flag(move |k, v| {
        if let Some(app) = w.upgrade() {
            change(&app, |st| prefs::set_flag(st, &k, v));
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_number(move |k, v| {
        if let Some(app) = w.upgrade() {
            change(&app, |st| prefs::set_number(st, &k, v));
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_text(move |k, v| {
        if let Some(app) = w.upgrade() {
            change(&app, |st| prefs::set_text(st, &k, &v));
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_choice(move |k, i| {
        if let Some(app) = w.upgrade() {
            if k == "email.security" {
                if let Some((_, v)) = SECURITY.get(i.max(0) as usize) {
                    alert_edit(&app, "email.security", v);
                }
                return;
            }
            change(&app, |st| prefs::set_choice(st, &k, i.max(0) as usize));
        }
    });
    let w = Rc::downgrade(app);
    s.on_choose_folder(move |k| {
        if let Some(app) = w.upgrade() {
            let done: fn(&App, Vec<PathBuf>) = match k.as_str() {
                "backup_folder" => |app, p| set_folder(app, "backup_folder", p.into_iter().next()),
                "rescue_folder" => |app, p| set_folder(app, "rescue_folder", p.into_iter().next()),
                "audio_folder" => |app, p| set_folder(app, "audio_folder", p.into_iter().next()),
                "archive_library" => {
                    |app, p| set_folder(app, "archive_library", p.into_iter().next())
                }
                _ => return,
            };
            choose(&app, Pick::Folder, "Choose a folder", None, done);
        }
    });
    let w = Rc::downgrade(app);
    s.on_clear_folder(move |k| {
        if let Some(app) = w.upgrade() {
            set_folder(&app, &k, None);
        }
    });
    let w = Rc::downgrade(app);
    s.on_set_service(move |v| {
        if let Some(app) = w.upgrade() {
            set_service(&app, v);
        }
    });
    let w = Rc::downgrade(app);
    s.on_alert_edit(move |k, v| {
        if let Some(app) = w.upgrade() {
            alert_edit(&app, &k, &v);
        }
    });
    let w = Rc::downgrade(app);
    s.on_secret_edit(move |k, v| {
        if let Some(app) = w.upgrade() {
            app.pages.settings.state.borrow_mut().secret_edit(&k, &v);
            render(&app);
        }
    });
    s.on_save_alerts(with(app, save_alerts));
    s.on_test_alert(with(app, test_alert));
    render(app);
}

/// Apply `f` to the settings; save and pass the change on when it applied.
fn change(app: &App, f: impl FnOnce(&mut crate::settings::Settings) -> bool) {
    let ok = f(&mut app.settings.borrow_mut());
    if ok {
        saved(app);
    }
    render(app);
}

/// A folder setting (`None`: the default).
pub fn set_folder(app: &App, key: &str, p: Option<PathBuf>) {
    change(app, |s| prefs::set_folder(s, key, p));
}

/// Save, then hand the settings to the pages that keep a copy.
fn saved(app: &App) {
    let err = match &app.opts.settings {
        Some(p) => app.settings.borrow().save(p).err(),
        None => None,
    };
    app.pages.settings.state.borrow_mut().save_error =
        err.map(|e| format!("Settings not saved: {e}"));
    let s = app.settings.borrow().clone();
    app.with_ui(|ui| ui.global::<Theme>().set_reduced_motion(s.reduced_motion));
    app.apply_scheme();
    {
        let mut b = app.backup.borrow_mut();
        if !b.phase.busy() {
            b.folder = s.backup_folder.clone().or(b.folder.take());
            b.passes = s.passes;
            b.extract = s.extract;
            b.eject = s.auto_eject;
        }
    }
    {
        let mut a = app.pages.audio.state.borrow_mut();
        if !a.busy() {
            a.flac = s.audio_flac;
            if s.audio_folder.is_some() {
                a.folder = s.audio_folder.clone();
            }
        }
    }
    {
        let mut l = app.pages.library.state.borrow_mut();
        if !l.busy() && s.archive_library.is_some() {
            l.root = s.archive_library.clone();
        }
    }
    {
        let mut r = app.pages.rescue.state.borrow_mut();
        if let (false, Some(f)) = (r.busy(), s.rescue_folder.clone()) {
            r.set_folder(f);
        }
    }
    app.render();
}

fn alert_edit(app: &App, key: &str, value: &str) {
    app.pages.settings.state.borrow_mut().alert_edit(key, value);
    render(app);
}

/// The page was opened: read the alert settings and the service.
pub fn shown(app: &App) {
    load(app);
}

fn load(app: &App) {
    let b = app.backend.clone();
    background(
        app,
        "settings",
        move || (b.alerts_load(), b.service_state()),
        |app, (alerts, (running, on))| {
            {
                let mut st = app.pages.settings.state.borrow_mut();
                // Keep what was typed and not saved yet.
                st.set_alerts(alerts);
                st.set_service(Service { running, on });
            }
            render(app);
        },
    );
}

fn set_service(app: &App, on: bool) {
    let (library, names) = {
        let s = app.settings.borrow();
        (s.archive_library.clone(), s.archive_names)
    };
    {
        let mut st = app.pages.settings.state.borrow_mut();
        if st.service_busy {
            return;
        }
        st.service_busy = true;
        st.service_error = None;
    }
    render(app);
    let b = app.backend.clone();
    background(
        app,
        "service",
        move || {
            let r = b.service_set(on, library.as_deref(), names);
            (r, b.service_state())
        },
        |app, (r, (running, on))| {
            {
                let mut st = app.pages.settings.state.borrow_mut();
                st.set_service(Service { running, on });
                st.service_error = r.err();
            }
            render(app);
        },
    );
}

/// Save the alert fields typed so far (and the secrets).
pub fn save_alerts(app: &App) {
    let Some((keys, secrets)) = app.pages.settings.state.borrow_mut().save_alerts() else {
        return;
    };
    render(app);
    let b = app.backend.clone();
    background(
        app,
        "alerts",
        move || {
            let mut failed = Vec::new();
            for (k, v) in keys {
                if let Err(e) = b.alerts_set(&k, &v) {
                    failed.push((k, v, e));
                }
            }
            for (k, v) in secrets {
                if let Err(e) = b.alerts_secret(&k, &v) {
                    failed.push((k, v, e));
                }
            }
            (failed, b.alerts_load())
        },
        |app, (failed, form)| {
            app.pages
                .settings
                .state
                .borrow_mut()
                .alerts_saved(failed, form);
            render(app);
        },
    );
}

/// Send a test alert.
pub fn test_alert(app: &App) {
    if !app.pages.settings.state.borrow_mut().start_test() {
        return;
    }
    render(app);
    let b = app.backend.clone();
    background(
        app,
        "test alert",
        move || b.alerts_test(),
        |app, r| {
            app.pages.settings.state.borrow_mut().tested(r);
            render(app);
        },
    );
}

/// Ctrl+Return: nothing to start on this page.
pub fn start(_app: &App) {}

/// Ctrl+.: nothing runs on this page.
pub fn ask_stop(_app: &App) {}

/// F5: read the alert settings and the service again.
pub fn refresh(app: &App) {
    load(app);
}

/// A dialog of this page (id 90 to 99) was confirmed: none.
pub fn answer(_app: &App, _id: u32) {}

fn path(p: &Option<PathBuf>) -> SharedString {
    ss(p.as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default())
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<SettingsState>();
    let c = app.settings.borrow();
    let st = app.pages.settings.state.borrow();
    s.set_save_error(ss(st.save_error.clone().unwrap_or_default()));
    s.set_notify(c.notify);
    s.set_scheme(prefs::scheme_index(&c) as i32);
    s.set_backup_folder(path(&c.backup_folder));
    s.set_passes(c.passes as i32);
    s.set_extract(c.extract);
    s.set_auto_eject(c.auto_eject);
    s.set_ecc_after(c.ecc_after_backup);
    let r = prefs::redundancy_index(&c);
    s.set_redundancy(r as i32);
    s.set_redundancy_text(ss(REDUNDANCY[r].2));
    s.set_rescue_folder(path(&c.rescue_folder));
    s.set_wait_reconnect(c.wait_reconnect.min(i32::MAX as u64) as i32);
    s.set_read_timeout(c.read_timeout.min(i32::MAX as u32) as i32);
    s.set_audio_folder(path(&c.audio_folder));
    s.set_audio_flac(c.audio_flac);
    s.set_library_folder(path(&c.archive_library));
    s.set_archive_minutes(c.archive_minutes as i32);
    s.set_archive_sound(c.archive_sound);
    s.set_archive_names(c.archive_names);
    s.set_service_on(st.service.is_some_and(|v| v.on));
    s.set_service_busy(st.service_busy);
    let (t, tn) = st.service_text(c.archive_library.is_some());
    s.set_service_text(ss(t));
    s.set_service_tone(tone(tn));
    s.set_opt_ins_on(prefs::opt_ins_on(&c) as i32);
    s.set_preserve_subchannel(c.preserve_subchannel);
    s.set_preserve_timing(c.preserve_timing);
    s.set_allow_drive_state(c.allow_drive_state);
    s.set_read_speed(ss(&c.read_speed));
    s.set_retry_speed(ss(&c.retry_speed));
    s.set_set_retries(c.drive_retries.is_some());
    s.set_drive_retries(c.drive_retries.map_or(3, i32::from));
    s.set_drive_state_errors(ss(c.drive_state_errors().join("\n")));
    s.set_allow_writing(c.allow_writing);
    let f = st.form();
    s.set_alerts_readable(matches!(st.alerts, Some(Ok(_))));
    s.set_desktop(f.desktop);
    s.set_ntfy(f.ntfy);
    s.set_ntfy_server(ss(&f.ntfy_server));
    s.set_ntfy_topic(ss(&f.ntfy_topic));
    s.set_ntfy_token_set(f.ntfy_token_set);
    s.set_webhook(f.webhook);
    s.set_webhook_url(ss(&f.webhook_url));
    s.set_webhook_token_set(f.webhook_token_set);
    s.set_email(f.email);
    s.set_email_server(ss(&f.email_server));
    s.set_email_port(i32::from(f.email_port.max(1)));
    s.set_email_security(f.email_security.min(2) as i32);
    s.set_email_username(ss(&f.email_username));
    s.set_email_from(ss(&f.email_from));
    s.set_email_to(ss(&f.email_to));
    s.set_smtp_password_set(f.smtp_password_set);
    s.set_can_save_alerts(st.alerts_blocker().is_none());
    s.set_can_test(matches!(st.alerts, Some(Ok(_))) && !st.testing && !st.saving_alerts);
    s.set_alerts_busy(st.testing || st.saving_alerts);
    let (t, tn) = st.alert_text();
    s.set_alert_text(ss(t));
    s.set_alert_tone(tone(tn));
}
