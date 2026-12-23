// SPDX-License-Identifier: GPL-3.0-or-later
//! drivesalvage-gui: the drivesalvage desktop app (Slint).
//!
//!   drivesalvage-gui                 the app
//!   drivesalvage-gui --demo          made-up drives and disc, no device I/O
//!   drivesalvage-gui --screenshot DIR [--only NAME] [--size WxH]
//!                                    render the named states to PNG with the
//!                                    software renderer (no window, no display)
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use drivesalvage_gui::app::{App, Options};
use drivesalvage_gui::backend::{appcore::AppcoreBackend, demo::DemoBackend, Backend};
use drivesalvage_gui::ui::AppWindow;
use slint::ComponentHandle;

const HELP: &str = "drivesalvage-gui: the drivesalvage desktop app

Usage:
  drivesalvage-gui [--demo] [--gallery]
  drivesalvage-gui --screenshot DIR [--only NAME] [--size WxH]...
  drivesalvage-gui --version

Options:
  --demo             Made-up drives and a made-up scratched disc; no device
                     is opened and nothing is written. Shows the gallery.
  --gallery          Show the component gallery in the sidebar.
  --screenshot DIR   Render every named state at 1280x800 and 420x800, at
                     scale 1 and 2, to DIR/NAME-WxH@Sx.png with the software
                     renderer (no window), then exit.
  --only NAME        With --screenshot: only states whose name contains NAME.
  --size WxH         With --screenshot: this window size (logical pixels) in
                     place of 1280x800 and 420x800; may be given again.

Environment:
  DRIVESALVAGE_GUI_VENDOR   Use only drives with this INQUIRY vendor (sysfs).
  DRIVESALVAGE_GUI_DRIVES   Use only these device nodes (colon-separated).

The command-line tool is drivesalvage (man drivesalvage); the handbook is
/usr/share/doc/drivesalvage/HANDBOOK.md.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // The vdrive daemon is started as `<this program> vdrive daemon
    // --detached` (drivesalvage::vdrive_os::ensure_daemon runs the current
    // executable; the Virtual drives page starts it): serve it here,
    // without a window.
    if args.first().map(String::as_str) == Some("vdrive") {
        let done = match drivesalvage::vdrive_os::parse(&args[1..]) {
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
            eprintln!("drivesalvage-gui: {}", done.err);
        }
        return ExitCode::from(done.code);
    }
    // The Burn page runs a confirmed write as `<this program> burn|write-image
    // ... --write --confirm ID --progress jsonl` (drivesalvage_appcore::burn):
    // the command's own checks, confirmation and signal handling, in a
    // process of its own, without a window.
    if matches!(
        args.first().map(String::as_str),
        Some("burn" | "write-image")
    ) {
        let done = drivesalvage::api::run(&args);
        if !done.out.is_empty() {
            println!("{}", done.out);
        }
        if !done.err.is_empty() {
            eprintln!("{}", done.err);
        }
        return ExitCode::from(done.code);
    }
    let mut demo = false;
    let mut gallery = false;
    let mut shots: Option<PathBuf> = None;
    let mut only: Option<String> = None;
    let mut sizes: Vec<(u32, u32)> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--demo" => demo = true,
            "--gallery" => gallery = true,
            "--screenshot" => match it.next() {
                Some(d) => shots = Some(PathBuf::from(d)),
                None => return usage("--screenshot needs a folder"),
            },
            "--only" => match it.next() {
                Some(n) => only = Some(n.clone()),
                None => return usage("--only needs a name"),
            },
            "--size" => match it.next().map(|v| drivesalvage_gui::shots::parse_size(v)) {
                Some(Ok(s)) => sizes.push(s),
                Some(Err(e)) => return usage(&e),
                None => return usage("--size needs WIDTHxHEIGHT"),
            },
            "--version" | "-V" => {
                println!("drivesalvage-gui {}", drivesalvage::version_line());
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                print!("{HELP}");
                return ExitCode::SUCCESS;
            }
            other => return usage(&format!("unknown option '{other}'")),
        }
    }
    if let Some(dir) = shots {
        if sizes.is_empty() {
            sizes.extend_from_slice(drivesalvage_gui::shots::SIZES);
        }
        return match drivesalvage_gui::shots::run_sized(&dir, only.as_deref(), &sizes) {
            Ok(files) => {
                for f in files {
                    println!("{}", f.display());
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("drivesalvage-gui: {e}");
                ExitCode::FAILURE
            }
        };
    }
    drivesalvage_appcore::install_panic_hook();
    let _ = drivesalvage_appcore::log(
        None,
        "app-start",
        serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "app": "drivesalvage-gui"}),
    );
    let ui = match AppWindow::new() {
        Ok(ui) => ui,
        Err(e) => {
            eprintln!("drivesalvage-gui: cannot open a window: {e}");
            return ExitCode::FAILURE;
        }
    };
    let backend: Arc<dyn Backend> = if demo {
        Arc::new(DemoBackend::default())
    } else {
        Arc::new(AppcoreBackend::default())
    };
    let opts = Options {
        gallery: demo || gallery,
        settings: if demo {
            None
        } else {
            Options::default().settings
        },
        ..Options::default()
    };
    let _app = App::install(&ui, backend, opts);
    ui.invoke_focus_start();
    let ran = ui.run();
    let _ = drivesalvage_appcore::log(None, "app-stop", serde_json::Value::Null);
    match ran {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("drivesalvage-gui: {e}");
            ExitCode::FAILURE
        }
    }
}

fn usage(e: &str) -> ExitCode {
    eprintln!("drivesalvage-gui: {e}\n\n{HELP}");
    ExitCode::from(2)
}
