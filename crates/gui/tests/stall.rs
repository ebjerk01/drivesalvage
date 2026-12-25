// SPDX-License-Identifier: GPL-3.0-or-later
//! The stall banner's "Stop waiting", with
//! Slint's testing backend: a watched mock drive whose READ never returns
//! stalls, the banner says so and stays, "Stop waiting" ends the wait (the
//! command is abandoned, as `drivesalvage::stall` does for Ctrl-C), and the
//! banner and the stop request go once the stall is over.
//!
//! A test binary of its own: the stall and its stop request are
//! process-wide.

use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use drivesalvage::stall::{self, Sink};
use drivesalvage_appcore::stall::{STOPPING, STOP_WAITING};
use drivesalvage_gui::app::{self, App, Options};
use drivesalvage_gui::backend::demo::{DemoBackend, DEMO_BLOCKS};
use drivesalvage_gui::ui::{AppState, AppWindow};
use drivesalvage_transport::mmc::MmcCommand;
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};
use drivesalvage_transport::{Transport, Watched};
use slint::{ComponentHandle, LogicalSize};

fn setup() -> (AppWindow, Rc<App>) {
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppWindow::new().unwrap();
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.show().unwrap();
    let app = App::install(
        &ui,
        Arc::new(DemoBackend {
            delay: Duration::ZERO,
            chunk: DEMO_BLOCKS / 40,
        }),
        Options {
            probe: false,
            desktop: false,
            gallery: false,
            settings: None,
        },
    );
    (ui, app)
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let t = Instant::now();
    while !done() {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
        app::pump();
    }
}

/// A gate the drive's READ waits on until the test opens it.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    fn open(&self) {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
    }
}

/// A drive that never answers READ (10) until the gate opens.
struct Stuck(Gate);

impl MmcDevice for Stuck {
    fn execute(&mut self, _cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        let g = self.0 .0 .0.lock().unwrap();
        let _g = self.0 .0 .1.wait_while(g, |open| !*open).unwrap();
        MmcReply::Good {
            transferred: buf.len(),
        }
    }

    fn execute_out(&mut self, _cdb: &[u8], _data: &[u8]) -> MmcReply {
        MmcReply::Good { transferred: 0 }
    }
}

#[test]
fn stop_waiting_ends_a_stalled_read() {
    let (ui, app) = setup();
    let s = ui.global::<AppState>();
    app.poll_stall();
    assert!(!s.get_stall_shown() && s.get_stall_action().is_empty());

    // A read through the stall watch, wired as `stall::watch` does for the
    // Disc backup job (appcore::backup): 50 ms timeout, 1 s grace, the
    // app's stop request, reported to the app. The mock drive lives on the
    // watch's I/O thread; the read runs on a thread of its own.
    let gate = Gate::default();
    let g = gate.clone();
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut w = Watched::spawn(move || MockTransport::new().with_mmc(Stuck(g)))
            .unwrap()
            .with_config(stall::config(Some(1)))
            .with_timeout(Duration::from_millis(50))
            .with_cancel(stall::stop_requested)
            .with_observer(stall::observer(Sink::Quiet));
        let mut b = vec![0u8; 2048];
        let r = w.mmc_in(&MmcCommand::read10(16, 1), &mut b).map(|_| ());
        let _ = tx.send(r.map_err(|e| stall::is_stall(&e)));
        stall::entries(&w)
    });

    // The stall shows as a banner with "Stop waiting" and stays; it is not
    // a toast.
    wait("the stall", || stall::current().is_some());
    app.poll_stall();
    assert!(s.get_stall_shown());
    assert!(!s.get_toast_shown());
    assert!(
        s.get_stall_text().contains("No answer for"),
        "{}",
        s.get_stall_text()
    );
    assert_eq!(s.get_stall_action(), STOP_WAITING);
    assert!(
        !s.get_stall_text().contains("Ctrl-C"),
        "the app's stop key is Ctrl+."
    );
    assert!(s.get_stall_action_enabled());
    assert!(!s.get_stall_action_hint().is_empty());
    // It stays while the drive hangs.
    app.poll_stall();
    assert!(s.get_stall_shown() && s.get_stall_action() == STOP_WAITING);
    assert!(rx.try_recv().is_err(), "still waiting");

    // Stop waiting: the read is given up on and ends as a stall.
    s.invoke_stall_action_clicked();
    assert!(stall::stop_requested());
    assert_eq!(s.get_stall_action(), STOPPING);
    assert!(!s.get_stall_action_enabled(), "asked once");
    let r = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the read came back after Stop waiting");
    assert_eq!(r, Err(true), "abandoned as a stall");

    // The stall is over: the toast goes and the stop request with it, so
    // the next stall is not ended before anyone asks.
    wait("the stall to end", || stall::current().is_none());
    app.poll_stall();
    assert!(!s.get_stall_shown());
    assert!(s.get_stall_action().is_empty());
    assert!(!stall::stop_requested());
    // Nothing to stop now.
    app.stop_waiting();
    assert!(!stall::stop_requested());

    // An ordinary toast has no action.
    app.toast(&drivesalvage_gui::backup::Notice {
        text: "Saved".into(),
        tone: drivesalvage_gui::backup::Tone::Good,
    });
    assert!(s.get_toast_action().is_empty());

    gate.open();
    let recs = reader.join().unwrap();
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert!(recs[0].abandoned(), "{recs:?}");
}
