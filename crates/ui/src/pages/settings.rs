// SPDX-License-Identifier: GPL-3.0-or-later
//! Settings: folders, defaults, appearance, and the opt-in options that
//! change what is kept from a disc (grey options) or set on a drive (drive
//! state). Everything that changes a drive or keeps protection-significant
//! data is off by default.
//!
//! Provenance: original code over GTK4/libadwaita.

use adw::prelude::*;
use drivesalvage_appcore::settings::Scheme;

use super::Page;
use crate::app::Ctx;
use crate::widgets;

const DRIVE_STATE_TEXT: &str = "Sets the drive's read speed and its own read-retry count for the run \
    (SET CD SPEED / SET STREAMING, MODE SELECT page 01h; volatile, never saved in the drive) and restores \
    both at the end, also after an error or Cancel. Tested on the virtual drive only, not yet on a real \
    drive. Needs root (CAP_SYS_RAWIO); otherwise the read is refused before it starts. A second forced \
    quit skips the restore; the drive returns to its defaults when the disc is removed or at power-off.";

const GREY_TEXT: &str = "Keep data that copy-protection schemes can depend on. Recovery only: \
    drivesalvage never decrypts and never removes a protection. Off by default; the files get larger.";

pub fn page(ctx: &Ctx) -> Page {
    let pp = adw::PreferencesPage::new();
    let s = ctx.settings();

    let general = adw::PreferencesGroup::builder().title("General").build();
    let scheme = adw::ComboRow::builder()
        .title("Appearance")
        .model(&gtk::StringList::new(&["Follow system", "Light", "Dark"]))
        .selected(match s.scheme {
            Scheme::System => 0,
            Scheme::Light => 1,
            Scheme::Dark => 2,
        })
        .build();
    general.add(&scheme);
    let notify = adw::SwitchRow::builder()
        .title("Notify when a job ends")
        .subtitle("A desktop notification with the result")
        .active(s.notify)
        .build();
    general.add(&notify);
    pp.add(&general);
    pp.add(&super::settings_alerts::group(ctx));

    let backup = adw::PreferencesGroup::builder()
        .title("Disc backup")
        .build();
    let folder_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Backup folder")
        .subtitle(
            s.backup_folder
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Not chosen".into()),
        )
        .build();
    let folder_btn = widgets::button("Choose…", None);
    folder_btn.set_valign(gtk::Align::Center);
    folder_row.add_suffix(&folder_btn);
    backup.add(&folder_row);
    let passes = adw::SpinRow::with_range(1.0, 99.0, 1.0);
    passes.set_title("Read passes");
    passes.set_subtitle("The first pass reads forward; the rest retry failed sectors one by one");
    passes.set_value(f64::from(s.passes));
    backup.add(&passes);
    let extract = adw::SwitchRow::builder()
        .title("Extract intact files")
        .active(s.extract)
        .build();
    backup.add(&extract);
    let eject = adw::SwitchRow::builder()
        .title("Eject when finished")
        .subtitle("Only after a backup with every file intact")
        .active(s.auto_eject)
        .build();
    backup.add(&eject);
    let ecc_after = adw::SwitchRow::builder()
        .title("Also create error-correction data")
        .subtitle("IMAGE.ecc next to the image of a backup in which every sector was read")
        .active(s.ecc_after_backup)
        .build();
    backup.add(&ecc_after);
    let redundancy = adw::ComboRow::builder()
        .title("Error-correction redundancy")
        .build();
    redundancy.set_model(Some(&gtk::StringList::new(
        &drivesalvage_appcore::ecc::REDUNDANCY.map(|r| r.1),
    )));
    let red_index = |v: &str| {
        drivesalvage_appcore::ecc::REDUNDANCY
            .iter()
            .position(|r| r.0 == v)
            .unwrap_or(1) as u32
    };
    redundancy.set_selected(red_index(&s.ecc_redundancy));
    redundancy.set_subtitle(
        drivesalvage_appcore::ecc::REDUNDANCY[red_index(&s.ecc_redundancy) as usize].2,
    );
    backup.add(&redundancy);
    pp.add(&backup);

    let rescue = adw::PreferencesGroup::builder()
        .title("Disk rescue")
        .build();
    let rescue_row = adw::ActionRow::builder()
        .use_markup(false)
        .title("Rescue folder")
        .subtitle(
            s.rescue_folder
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "Not chosen".into()),
        )
        .build();
    let rescue_btn = widgets::button("Choose…", None);
    rescue_btn.set_valign(gtk::Align::Center);
    rescue_row.add_suffix(&rescue_btn);
    rescue.add(&rescue_row);
    let wait = adw::SpinRow::with_range(0.0, 86_400.0, 10.0);
    wait.set_title("Wait for a disconnected disk (seconds)");
    wait.set_subtitle("0: off. Applies to new rescues");
    wait.set_value(s.wait_reconnect as f64);
    rescue.add(&wait);
    let timeout = adw::SpinRow::with_range(0.0, 300.0, 1.0);
    timeout.set_title("Read timeout (seconds)");
    timeout.set_subtitle("0: the kernel's default (30 s)");
    timeout.set_value(f64::from(s.read_timeout));
    rescue.add(&timeout);
    pp.add(&rescue);

    let grey = adw::PreferencesGroup::builder()
        .title("Preservation options")
        .description(GREY_TEXT)
        .build();
    let sub = adw::SwitchRow::builder()
        .title("Keep subchannel data")
        .subtitle("Store the subchannel of every CD sector read in new backup projects")
        .active(s.preserve_subchannel)
        .build();
    let timing = adw::SwitchRow::builder()
        .title("Keep read timing")
        .subtitle("Store how long every read took in new backup projects")
        .active(s.preserve_timing)
        .build();
    grey.add(&sub);
    grey.add(&timing);
    pp.add(&grey);

    let ds = adw::PreferencesGroup::builder()
        .title("Drive speed and retries")
        .description(DRIVE_STATE_TEXT)
        .build();
    let allow = adw::SwitchRow::builder()
        .title("Change drive settings during a read")
        .subtitle("Off: the drive's settings are left alone")
        .active(s.allow_drive_state)
        .build();
    ds.add(&allow);
    let read_speed = adw::EntryRow::builder()
        .title("Read speed (max, min, 8x, or kB/s); empty: unchanged")
        .text(&s.read_speed)
        .build();
    let retry_speed = adw::EntryRow::builder()
        .title("Retry speed (for passes after the first); empty: the read speed")
        .text(&s.retry_speed)
        .build();
    let set_retries = adw::SwitchRow::builder()
        .title("Set the drive's retry count")
        .active(s.drive_retries.is_some())
        .build();
    let retries = adw::SpinRow::with_range(0.0, 255.0, 1.0);
    retries.set_title("Drive retries");
    retries.set_value(f64::from(s.drive_retries.unwrap_or(5)));
    let error = widgets::label("", &["error"]);
    for w in [
        read_speed.upcast_ref::<gtk::Widget>(),
        retry_speed.upcast_ref(),
        set_retries.upcast_ref(),
        retries.upcast_ref(),
    ] {
        ds.add(w);
    }
    pp.add(&ds);
    let writing = adw::PreferencesGroup::builder()
        .title("Writing")
        .description(
            "Everything else in this app only reads. With this on, the Burn page can write discs and USB \
             sticks; each write still needs a dry run and the typed identity of the drive and disc (or the \
             stick). Off by default.",
        )
        .build();
    let allow_writing = adw::SwitchRow::builder()
        .title("Allow burning discs and writing USB sticks")
        .subtitle("Off: the Burn page only shows what would be written")
        .active(s.allow_writing)
        .build();
    writing.add(&allow_writing);
    pp.add(&writing);
    let err_group = adw::PreferencesGroup::new();
    err_group.add(&error);
    pp.add(&err_group);

    let sync_sensitivity = {
        let (allow, read_speed, retry_speed, set_retries, retries) = (
            allow.clone(),
            read_speed.clone(),
            retry_speed.clone(),
            set_retries.clone(),
            retries.clone(),
        );
        move || {
            let on = allow.is_active();
            read_speed.set_sensitive(on);
            retry_speed.set_sensitive(on);
            set_retries.set_sensitive(on);
            retries.set_sensitive(on && set_retries.is_active());
        }
    };
    sync_sensitivity();

    // Every change is saved at once.
    {
        let ctx2 = ctx.clone();
        scheme.connect_selected_notify(move |c| {
            let v = match c.selected() {
                1 => Scheme::Light,
                2 => Scheme::Dark,
                _ => Scheme::System,
            };
            ctx2.update_settings(|s| s.scheme = v);
        });
    }
    let switch = |row: &adw::SwitchRow, f: fn(&mut drivesalvage_appcore::Settings, bool)| {
        let ctx2 = ctx.clone();
        row.connect_active_notify(move |r| {
            let v = r.is_active();
            ctx2.update_settings(|s| f(s, v));
        });
    };
    switch(&notify, |s, v| s.notify = v);
    switch(&extract, |s, v| s.extract = v);
    switch(&eject, |s, v| s.auto_eject = v);
    switch(&ecc_after, |s, v| s.ecc_after_backup = v);
    {
        let ctx2 = ctx.clone();
        redundancy.connect_selected_notify(move |r| {
            if let Some(x) = drivesalvage_appcore::ecc::REDUNDANCY.get(r.selected() as usize) {
                r.set_subtitle(x.2);
                if ctx2.settings().ecc_redundancy != x.0 {
                    ctx2.update_settings(|s| s.ecc_redundancy = x.0.into());
                }
            }
        });
    }
    switch(&sub, |s, v| s.preserve_subchannel = v);
    switch(&timing, |s, v| s.preserve_timing = v);
    switch(&allow, |s, v| s.allow_drive_state = v);
    switch(&allow_writing, |s, v| s.allow_writing = v);
    {
        let (ctx2, retries) = (ctx.clone(), retries.clone());
        set_retries.connect_active_notify(move |r| {
            let v = r.is_active().then(|| retries.value() as u8);
            ctx2.update_settings(|s| s.drive_retries = v);
        });
    }
    {
        let (ctx2, set_retries) = (ctx.clone(), set_retries.clone());
        retries.connect_value_notify(move |r| {
            if set_retries.is_active() {
                let v = r.value() as u8;
                ctx2.update_settings(|s| s.drive_retries = Some(v));
            }
        });
    }
    for (spin, which) in [(&passes, 0), (&wait, 1), (&timeout, 2)] {
        let ctx2 = ctx.clone();
        spin.connect_value_notify(move |r| {
            let v = r.value();
            ctx2.update_settings(|s| match which {
                0 => s.passes = v as u32,
                1 => s.wait_reconnect = v as u64,
                _ => s.read_timeout = v as u32,
            });
        });
    }
    for (entry, retry) in [(&read_speed, false), (&retry_speed, true)] {
        let ctx2 = ctx.clone();
        entry.connect_changed(move |e| {
            let v = e.text().to_string();
            ctx2.update_settings(|s| {
                if retry {
                    s.retry_speed = v;
                } else {
                    s.read_speed = v;
                }
            });
        });
    }
    for (btn, row, backup) in [
        (&folder_btn, &folder_row, true),
        (&rescue_btn, &rescue_row, false),
    ] {
        let (ctx2, row) = (ctx.clone(), row.clone());
        btn.connect_clicked(move |_| {
            let (ctx3, row) = (ctx2.clone(), row.clone());
            widgets::choose_folder(&ctx2.window, "Choose a folder", move |p| {
                row.set_subtitle(&p.display().to_string());
                ctx3.update_settings(|s| {
                    if backup {
                        s.backup_folder = Some(p);
                    } else {
                        s.rescue_folder = Some(p);
                    }
                });
            });
        });
    }
    // Keep the page in step when another page changes a setting.
    {
        let (passes, extract, eject, folder_row, rescue_row, error) = (
            passes.clone(),
            extract.clone(),
            eject.clone(),
            folder_row.clone(),
            rescue_row.clone(),
            error.clone(),
        );
        let sync_sensitivity = sync_sensitivity.clone();
        let (ecc_after, redundancy) = (ecc_after.clone(), redundancy.clone());
        ctx.on_settings_changed(move |s| {
            if passes.value() as u32 != s.passes {
                passes.set_value(f64::from(s.passes));
            }
            if extract.is_active() != s.extract {
                extract.set_active(s.extract);
            }
            if eject.is_active() != s.auto_eject {
                eject.set_active(s.auto_eject);
            }
            if ecc_after.is_active() != s.ecc_after_backup {
                ecc_after.set_active(s.ecc_after_backup);
            }
            let i = red_index(&s.ecc_redundancy);
            if redundancy.selected() != i {
                redundancy.set_selected(i);
            }
            if let Some(f) = &s.backup_folder {
                folder_row.set_subtitle(&f.display().to_string());
            }
            if let Some(f) = &s.rescue_folder {
                rescue_row.set_subtitle(&f.display().to_string());
            }
            let errs = s.drive_state_errors();
            error.set_visible(!errs.is_empty());
            error.set_text(&errs.join("\n"));
            sync_sensitivity();
        });
    }
    error.set_visible(false);
    Page::new("settings", "Settings", "preferences-system-symbolic", pp)
}
