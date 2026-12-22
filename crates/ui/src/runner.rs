// SPDX-License-Identifier: GPL-3.0-or-later
//! Worker threads for the window: jobs (logged, cancellable, with progress)
//! and short background tasks (probes, listings). The toolkit-neutral job
//! model is `drivesalvage_appcore::task`; this is its glib glue: results
//! come back to the main loop through a channel, and the main thread never
//! waits on I/O.
//!
//! Provenance: original code.

use std::sync::atomic::AtomicBool;

use drivesalvage_appcore::task::{self, Event};
use drivesalvage_appcore::{Result, Update};
use gtk::glib;

use crate::app::Ctx;

/// A job that is running: cancel it with [`task::Handle::cancel`].
pub type Job = task::Handle;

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
    let (tx, rx) = async_channel::unbounded::<Event<T>>();
    let job = task::spawn(title, work, move |e| {
        let _ = tx.send_blocking(e);
    });
    ctx.job_started();
    let ctx = ctx.clone();
    let title = title.to_owned();
    glib::spawn_future_local(async move {
        let mut on_done = Some(on_done);
        while let Ok(m) = rx.recv().await {
            match m {
                Event::Update(u) => on_update(u),
                Event::Done(r) => {
                    let summary = on_done.take().map(|f| f(&r)).unwrap_or_default();
                    ctx.job_finished(&title, &summary, r.is_ok());
                    break;
                }
            }
        }
    });
    job
}

/// Run `work` on a worker thread and hand its result to `done` on the main
/// thread. For short reads (probes, listings, previews), not jobs.
pub fn background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(T) + 'static,
) {
    let (tx, rx) = async_channel::bounded::<T>(1);
    task::background(work, move |v| {
        let _ = tx.send_blocking(v);
    });
    glib::spawn_future_local(async move {
        if let Ok(v) = rx.recv().await {
            done(v);
        }
    });
}
