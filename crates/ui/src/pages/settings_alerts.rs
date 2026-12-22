// SPDX-License-Identifier: GPL-3.0-or-later
//! The "Alerts" group of Settings: where alerts about archive batches and
//! library checks go. Thin rows over `drivesalvage_appcore::alerts`; every change
//! is saved at once (text when it is applied), a refused value is explained.
//!
//! Provenance: original code over GTK4/libadwaita.

use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use drivesalvage_appcore::alerts::{self, Form};

use crate::app::Ctx;
use crate::widgets;

const TEXT: &str =
    "Archive batches and library checks can tell you when a disc needs you, a batch \
    is done or space runs low. Desktop notifications are on when a desktop is running; the network \
    ways are off until you switch them on and send nothing else. Passwords and tokens are kept in \
    a file only you can read.";

pub fn group(ctx: &Ctx) -> adw::PreferencesGroup {
    let dir = Rc::new(alerts::dir());
    let (form, load_error) = match alerts::load(&dir) {
        Ok(f) => (f, None),
        Err(e) => (Form::default(), Some(e)),
    };
    let g = adw::PreferencesGroup::builder()
        .title("Alerts")
        .description(TEXT)
        .build();
    let save = {
        let (ctx, dir) = (ctx.clone(), dir.clone());
        Rc::new(move |key: &str, value: &str| -> bool {
            match alerts::set(&dir, key, value) {
                Ok(()) => true,
                Err(e) => {
                    crate::app::show_error(&ctx.window, "Cannot save this alert setting", &e);
                    false
                }
            }
        })
    };
    let secret = {
        let (ctx, dir) = (ctx.clone(), dir.clone());
        Rc::new(
            move |name: &str, value: &str| match alerts::set_secret(&dir, name, value) {
                Ok(()) => ctx.toast("Saved"),
                Err(e) => crate::app::show_error(&ctx.window, "Cannot save the secret", &e),
            },
        )
    };

    let desktop = adw::SwitchRow::builder()
        .title("Desktop notifications")
        .active(form.desktop)
        .build();
    {
        let save = save.clone();
        desktop.connect_active_notify(move |r| {
            save("desktop", alerts::switch(r.is_active()));
        });
    }
    g.add(&desktop);

    // A sink: an expander with an on/off switch; switching on is refused
    // (and undone) until its fields check out.
    let sink = |title: &str, subtitle: &str, key: &'static str, on: bool| {
        let x = adw::ExpanderRow::builder()
            .title(title)
            .subtitle(subtitle)
            .show_enable_switch(true)
            .enable_expansion(on)
            .expanded(false)
            .build();
        let save = save.clone();
        x.connect_enable_expansion_notify(move |x| {
            let on = x.enables_expansion();
            if !save(key, alerts::switch(on)) && on {
                x.set_enable_expansion(false);
            }
        });
        x
    };
    let entry = |x: &adw::ExpanderRow, title: &str, text: &str, key: &'static str| {
        let e = adw::EntryRow::builder()
            .title(title)
            .text(text)
            .show_apply_button(true)
            .build();
        let save = save.clone();
        e.connect_apply(move |e| {
            save(key, &e.text());
        });
        x.add_row(&e);
        e
    };
    let password = |x: &adw::ExpanderRow, title: &str, set: bool, name: &'static str| {
        let p = adw::PasswordEntryRow::builder()
            .title(if set {
                format!("{title} (saved; type to replace)")
            } else {
                title.to_owned()
            })
            .show_apply_button(true)
            .build();
        let secret = secret.clone();
        p.connect_apply(move |p| {
            secret(name, &p.text());
            p.set_text("");
        });
        x.add_row(&p);
    };

    let ntfy = sink(
        "ntfy",
        "Push messages to a phone through an ntfy server",
        "ntfy.enabled",
        form.ntfy,
    );
    entry(&ntfy, "Server", &form.ntfy_server, "ntfy.server");
    entry(&ntfy, "Topic", &form.ntfy_topic, "ntfy.topic");
    password(&ntfy, "Access token", form.ntfy_token_set, "ntfy-token");
    g.add(&ntfy);

    let webhook = sink(
        "Webhook",
        "Each alert as JSON, posted to an address",
        "webhook.enabled",
        form.webhook,
    );
    entry(&webhook, "Address (URL)", &form.webhook_url, "webhook.url");
    password(
        &webhook,
        "Bearer token",
        form.webhook_token_set,
        "webhook-token",
    );
    g.add(&webhook);

    let email = sink(
        "E-mail",
        "Through your mail server (SMTP)",
        "email.enabled",
        form.email,
    );
    entry(&email, "Server", &form.email_server, "email.server");
    let port = adw::SpinRow::with_range(1.0, 65535.0, 1.0);
    port.set_title("Port");
    port.set_value(f64::from(form.email_port));
    {
        let save = save.clone();
        port.connect_value_notify(move |p| {
            save("email.port", &(p.value() as u16).to_string());
        });
    }
    email.add_row(&port);
    let titles: Vec<&str> = alerts::SECURITY.iter().map(|(t, _)| *t).collect();
    let security = adw::ComboRow::builder()
        .title("Encryption")
        .model(&gtk::StringList::new(&titles))
        .selected(form.email_security)
        .build();
    {
        let save = save.clone();
        security.connect_selected_notify(move |c| {
            if let Some((_, v)) = alerts::SECURITY.get(c.selected() as usize) {
                save("email.security", v);
            }
        });
    }
    email.add_row(&security);
    entry(&email, "Login name", &form.email_username, "email.username");
    password(&email, "Password", form.smtp_password_set, "smtp-password");
    entry(&email, "From", &form.email_from, "email.from");
    entry(&email, "To (comma-separated)", &form.email_to, "email.to");
    g.add(&email);

    // Screenshots: DRIVESALVAGE_UI_ALERTS_EXPAND=ntfy|webhook|email.
    match std::env::var("DRIVESALVAGE_UI_ALERTS_EXPAND").as_deref() {
        Ok("ntfy") => ntfy.set_expanded(true),
        Ok("webhook") => webhook.set_expanded(true),
        Ok("email") => email.set_expanded(true),
        _ => {}
    }

    let test = widgets::button("Send a _Test Alert", None);
    test.set_tooltip_text(Some("Sends a test alert through every way that is on"));
    {
        let (ctx, dir) = (ctx.clone(), dir.clone());
        test.connect_clicked(move |b| {
            b.set_sensitive(false);
            let (ctx, b, dir): (Ctx, gtk::Button, PathBuf) =
                (ctx.clone(), b.clone(), (*dir).clone());
            crate::runner::background(
                move || alerts::test(&dir),
                move |r| {
                    b.set_sensitive(true);
                    match r {
                        Ok(out) => {
                            let (ok, text) = alerts::test_summary(&out);
                            if ok {
                                ctx.toast(&text.replace('\n', "; "));
                            } else {
                                crate::app::show_error(
                                    &ctx.window,
                                    "The test alert did not get through everywhere",
                                    &text,
                                );
                            }
                        }
                        Err(e) => crate::app::show_error(&ctx.window, "No test alert sent", &e),
                    }
                },
            );
        });
    }
    test.set_halign(gtk::Align::Start);
    test.set_margin_top(12);
    g.add(&test);
    if let Some(e) = load_error {
        let l = widgets::label(
            &format!("The alert settings file cannot be read: {e}"),
            &["error"],
        );
        l.set_margin_top(6);
        g.add(&l);
    }
    g
}
