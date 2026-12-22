// SPDX-License-Identifier: GPL-3.0-or-later
//! The app's pages, one module each. To add a page: write a module with a
//! `page(ctx) -> Page` function and add it to [`all`] in sidebar order.
//!
//! Provenance: original code.

use gtk::prelude::*;

use crate::app::Ctx;

mod audio;
mod backup;
mod burn;
mod create;
mod diagnose;
mod drives;
mod ecc;
mod files;
mod images;
mod library;
mod library_check;
mod rescue;
mod salvage;
mod settings;
mod settings_alerts;
mod tape;
mod vdrives;
mod worklog;

/// One page of the sidebar.
pub struct Page {
    /// Stable id (`DRIVESALVAGE_UI_PAGE`, the `win.show-ID` action).
    pub id: &'static str,
    pub title: &'static str,
    /// A symbolic icon name.
    pub icon: &'static str,
    pub widget: gtk::Widget,
    /// Called when the page is shown.
    pub on_show: Option<Box<dyn Fn()>>,
    /// Ctrl+Return: the page's main action.
    pub start: Option<Box<dyn Fn()>>,
    /// Ctrl+.: cancel the page's job.
    pub cancel: Option<Box<dyn Fn()>>,
    /// F5: refresh what the page lists.
    pub refresh: Option<Box<dyn Fn()>>,
}

impl Page {
    pub fn new(
        id: &'static str,
        title: &'static str,
        icon: &'static str,
        widget: impl IsA<gtk::Widget>,
    ) -> Page {
        Page {
            id,
            title,
            icon,
            widget: widget.upcast(),
            on_show: None,
            start: None,
            cancel: None,
            refresh: None,
        }
    }
}

/// Every page, in sidebar order (the settings page last).
pub fn all(ctx: &Ctx) -> Vec<Page> {
    let mut v = vec![
        backup::page(ctx),
        audio::page(ctx),
        library::page(ctx),
        rescue::page(ctx),
        files::page(ctx),
        diagnose::page(ctx),
        images::page(ctx),
        salvage::page(ctx),
        create::page(ctx),
        burn::page(ctx),
        ecc::page(ctx),
        vdrives::page(ctx),
        drives::page(ctx),
        worklog::page(ctx),
        settings::page(ctx),
    ];
    // Tape capture only when this build has the `dv` commands
    // (DRIVESALVAGE_UI_TAPE=1 shows the page anyway).
    if tape::available() || std::env::var_os("DRIVESALVAGE_UI_TAPE").is_some() {
        let at = v.len() - 2;
        v.insert(at, tape::page(ctx));
    }
    v
}
