// SPDX-License-Identifier: GPL-3.0-or-later
//! Worker threads for the window: jobs (logged, cancellable, with progress)
//! and short background tasks (probes, listings). Results come back to the
//! main loop through a channel; the main thread never waits on I/O.
//!
//! Provenance: original code.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage_ui::{Result, Update};
use gtk::glib;

use crate::app::Ctx;

enum Msg<T> {
    Update(Update),
    Done(Result<T>),
}

/// A job that is running: cancel it with [`Job::cancel`].
#[derive(Clone)]
pub struct Job {
    stop: Arc<AtomicBool>,
}

impl Job {
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Run `work` on a worker thread as a job named `title`. `on_update` gets
/// every update on the main thread; `on_done` the result, after which the
/// app sends a desktop notification (when enabled) and counts the job as
/// finished for the close guard.
pub fn job<T: Send + 'static>(
    ctx: &Ctx,
    title: &str,
    work: impl FnOnce(&AtomicBool, &mut dyn FnMut(Update)) -> Result<T> + Send + 'static,
    on_update: impl Fn(Update) + 'static,
    on_done: impl FnOnce(&Result<T>) -> String + 'static,
) -> Job {
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = async_channel::unbounded::<Msg<T>>();
    let flag = stop.clone();
    std::thread::Builder::new()
        .name(format!("job: {title}"))
        .spawn(move || {
            let mut send = |u: Update| {
                let _ = tx.send_blocking(Msg::Update(u));
            };
            let r =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&flag, &mut send)))
                    .unwrap_or_else(|_| Err("Internal error; see the work log".into()));
            let _ = tx.send_blocking(Msg::Done(r));
        })
        .expect("spawn a worker thread");
    ctx.job_started();
    let ctx = ctx.clone();
    let title = title.to_owned();
    glib::spawn_future_local(async move {
        let mut on_done = Some(on_done);
        while let Ok(m) = rx.recv().await {
            match m {
                Msg::Update(u) => on_update(u),
                Msg::Done(r) => {
                    let summary = on_done.take().map(|f| f(&r)).unwrap_or_default();
                    ctx.job_finished(&title, &summary, r.is_ok());
                    break;
                }
            }
        }
    });
    Job { stop }
}

/// Run `work` on a worker thread and hand its result to `done` on the main
/// thread. For short reads (probes, listings, previews), not jobs.
pub fn background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(T) + 'static,
) {
    let (tx, rx) = async_channel::bounded::<T>(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(work());
    });
    glib::spawn_future_local(async move {
        if let Ok(v) = rx.recv().await {
            done(v);
        }
    });
}
