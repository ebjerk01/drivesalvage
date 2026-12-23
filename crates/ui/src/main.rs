// SPDX-License-Identifier: GPL-3.0-or-later
//! drivesalvage desktop app: GTK4 + libadwaita. The window and its pages are
//! in `app` and `pages`; every device and file operation runs on a worker
//! thread (`runner`), never on the main thread.
//!
//! Deprecated: the desktop app is `drivesalvage-gui` (crates/gui); this one
//! is kept for one release candidate as a fallback (docs/UI.md).
//!
//! Provenance: original code.

mod app;
mod pages;
mod runner;
mod widgets;

use drivesalvage_appcore as engine;
use gtk::glib;
use serde_json::json;

const HELP: &str = "drivesalvage-ui: the GTK 4 desktop app of drivesalvage (deprecated)

Usage:
  drivesalvage-ui
  drivesalvage-ui --version

The GTK app is deprecated and will be removed after 1.0.0-rc3; use
drivesalvage-gui, the desktop app the package installs. Both apps share
their settings, job index and work logs.
";

fn main() -> glib::ExitCode {
    // The vdrive daemon is started as `<this program> vdrive daemon
    // --detached` (drivesalvage::vdrive_os::ensure_daemon runs the current
    // executable): serve it here, without a window.
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("vdrive") {
        let done = match drivesalvage::vdrive_os::parse(&argv[1..]) {
            Ok(c @ drivesalvage::vdrive_os::Cmd::Daemon { .. }) => {
                drivesalvage::vdrive_os::run_cmd(&c)
            }
            Ok(_) => {
                drivesalvage::Done::fail("only `vdrive daemon` runs from the app; use drivesalvage")
            }
            Err(e) => drivesalvage::Done::fail(e),
        };
        if !done.out.is_empty() {
            println!("{}", done.out);
        }
        if !done.err.is_empty() {
            eprintln!("drivesalvage-ui: {}", done.err);
        }
        return glib::ExitCode::from(i32::from(done.code));
    }
    // The Burn page runs a confirmed write as `<this program> burn|write-image
    // ... --write --confirm ID --progress jsonl` (drivesalvage_appcore::burn): the
    // command's own checks, confirmation and signal handling, in a process
    // of its own, without a window.
    if matches!(
        argv.first().map(String::as_str),
        Some("burn" | "write-image")
    ) {
        let done = drivesalvage::api::run(&argv);
        if !done.out.is_empty() {
            println!("{}", done.out);
        }
        if !done.err.is_empty() {
            eprintln!("{}", done.err);
        }
        return glib::ExitCode::from(i32::from(done.code));
    }
    match argv.first().map(String::as_str) {
        Some("--help" | "-h") => {
            print!("{HELP}");
            return glib::ExitCode::SUCCESS;
        }
        Some("--version" | "-V") => {
            println!("drivesalvage-ui {}", drivesalvage::version_line());
            return glib::ExitCode::SUCCESS;
        }
        _ => {}
    }
    eprintln!("drivesalvage-ui: {}", app::DEPRECATED);
    engine::install_panic_hook();
    let _ = engine::log(
        None,
        "app-start",
        json!({"version": env!("CARGO_PKG_VERSION")}),
    );
    let result = app::run();
    let _ = engine::log(None, "app-stop", json!(null));
    result
}
