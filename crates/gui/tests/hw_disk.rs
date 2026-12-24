// SPDX-License-Identifier: GPL-3.0-or-later
//! Hardware test: the Drives, Diagnose and Disk rescue pages with the real
//! backend on ONE real disk the tester names (docs/HWTEST.md, "USB-SATA
//! bridge and SSD"). It reads the disk and writes only into the work folder.
//! Run by hand, as root, with the app limited to that disk:
//!
//!   DRIVESALVAGE_GUI_DRIVES  the disk's node (e.g. /dev/sdb), resolved from
//!                            its /dev/disk/by-id link just before the run
//!   DS_GUI_HW_DISK           the same node
//!   DS_GUI_HW_MODEL          the disk's ATA model; the test stops unless the
//!                            listed disk has it
//!   DS_GUI_HW_WORK           an empty folder on another disk for the rescue
//!   DS_GUI_HW_SECS           seconds to rescue before stopping (default 20)
//!
//! The rescue is stopped after DS_GUI_HW_SECS, started again (it must
//! resume from the map) and stopped again: a whole disk is not copied.
//! Without DS_GUI_HW_DISK the test does nothing.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::appcore::AppcoreBackend;
use drivesalvage_gui::backend::pages::Pages;
use drivesalvage_gui::backend::pages_b::PagesB;
use drivesalvage_gui::pages;
use drivesalvage_gui::ui::{AppState, AppWindow, PagePhase, RescueState};
use slint::{ComponentHandle, LogicalSize, Model};

fn wait(what: &str, secs: u64, done: impl Fn() -> bool) {
    let t = Instant::now();
    while !done() {
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
        app::pump();
    }
}

fn pump_for(secs: u64) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_millis(20));
        app::pump();
    }
}

#[test]
fn drives_diagnose_and_rescue_on_a_real_disk() {
    let Some(disk) = std::env::var_os("DS_GUI_HW_DISK").map(PathBuf::from) else {
        eprintln!("DS_GUI_HW_DISK not set: skipped (docs/HWTEST.md)");
        return;
    };
    let model = std::env::var("DS_GUI_HW_MODEL").expect("DS_GUI_HW_MODEL");
    let work = PathBuf::from(std::env::var_os("DS_GUI_HW_WORK").expect("DS_GUI_HW_WORK"));
    let secs: u64 = std::env::var("DS_GUI_HW_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);
    assert_eq!(
        std::env::var_os("DRIVESALVAGE_GUI_DRIVES").map(PathBuf::from),
        Some(disk.clone()),
        "limit the app to the test disk"
    );
    let backend = AppcoreBackend {
        settings: None,
        ..AppcoreBackend::default()
    };

    // Disk rescue's list: only the test disk, with its own model.
    let disks = backend.rescue_disks();
    eprintln!("rescue disks: {disks:#?}");
    assert_eq!(disks.len(), 1, "{disks:?}");
    assert_eq!(disks[0].node, disk);
    assert_eq!(
        disks[0].model, model,
        "the list must show the disk's own model"
    );
    eprintln!("rescue list title: {}", disks[0].title());

    // Drives: the same disk, its details (identity, SMART health).
    let devices = backend.devices();
    assert!(devices.iter().all(|d| d.node == disk), "{devices:?}");
    let d = devices.first().expect("the Drives page lists the disk");
    let details = backend.device_details(d).expect("details");
    eprintln!("drives details: {details:#?}");

    // Diagnose.
    assert!(
        !d.rotational,
        "an SSD behind a USB bridge must not be called a hard disk: {d:?}"
    );
    let diag = backend.diagnose(&disk).expect("diagnose");
    eprintln!(
        "diagnose: {:?} {} / {}",
        diag.state, diag.headline, diag.summary
    );

    // Disk rescue: start, stop, start again (resume), stop.
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.show().unwrap();
    let app = App::install(
        &ui,
        Arc::new(backend),
        Options {
            probe: false,
            desktop: false,
            gallery: false,
            settings: None,
        },
    );
    ui.global::<AppState>().invoke_navigate("rescue".into());
    pages::rescue::load(&app);
    pages::rescue::select_node(&app, disk.clone());
    pages::rescue::set_folder(&app, work.clone());
    let r = ui.global::<RescueState>();
    wait("the disk list and the first checks", 60, || {
        let r = ui.global::<RescueState>();
        !r.get_checking() && r.get_checks().row_count() > 0
    });
    // The page's own switch (reset whenever another disk is picked): the
    // user allows reading this disk.
    pages::rescue::set_flag(&app, "allow-device", true);
    pump_for(1);
    for round in 1..=2 {
        wait("the safety checks", 60, || {
            let r = ui.global::<RescueState>();
            !r.get_checking() && r.get_checks().row_count() > 0
        });
        for i in 0..r.get_checks().row_count() {
            let c = r.get_checks().row_data(i).unwrap();
            eprintln!("round {round} check: [{}] {} {}", c.word, c.title, c.detail);
        }
        assert!(r.get_can_start(), "{}", r.get_start_hint());
        eprintln!("round {round}: rescue into {}", r.get_target());
        pages::rescue::start(&app);
        pump_for(secs);
        assert!(
            r.get_busy(),
            "still running after {secs} s: {}",
            r.get_headline()
        );
        pages::rescue::stop(&app);
        wait("the rescue to stop", 120, || {
            let r = ui.global::<RescueState>();
            !r.get_busy() && r.get_has_result()
        });
        eprintln!(
            "round {round}: {:?} {} / {}",
            r.get_phase(),
            r.get_headline(),
            r.get_start_hint()
        );
        assert_ne!(r.get_phase(), PagePhase::Failed, "{}", r.get_headline());
        assert!(r.get_has_map());
    }
}
