// SPDX-License-Identifier: GPL-3.0-or-later
//! The toolkit-neutral job model: start work on a worker thread, stream its
//! progress [`Update`]s, cancel it, and get its result. Every event goes to a
//! sink the front end supplies; the sink runs on the worker thread, so it
//! only hands the event over to the UI thread (an `async_channel` the GTK
//! main loop awaits, `slint::invoke_from_event_loop`, or the plain
//! [`std::sync::mpsc`] channel of [`spawn_channel`] for tests and polling
//! front ends). Nothing here knows about a toolkit or a main loop.
//!
//! A job ends with exactly one [`Event::Done`], also when the work panics
//! (the panic hook writes the details to the work log; the result is then
//! an "Internal error" message). Cancelling sets the flag the work polls
//! between steps; the work decides when to stop and still sends `Done`.
//!
//! Provenance: original code.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crate::{Result, Update};

/// What a running job reports, in order: any number of updates, then one
/// result.
#[derive(Debug)]
pub enum Event<T> {
    Update(Update),
    Done(Result<T>),
}

/// A job that is running. Clones share the job; cancelling any of them
/// cancels it.
#[derive(Clone, Debug, Default)]
pub struct Handle {
    stop: Arc<AtomicBool>,
}

impl Handle {
    /// Ask the job to stop at its next check.
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// The message a job ends with when its work panicked.
pub const PANICKED: &str = "Internal error; see the work log";

/// Run `work` on a worker thread named after `title`. `work` gets the cancel
/// flag and a function to report updates; every update and then the result
/// go to `sink` (on the worker thread).
pub fn spawn<T: Send + 'static>(
    title: &str,
    work: impl FnOnce(&AtomicBool, &mut dyn FnMut(Update)) -> Result<T> + Send + 'static,
    mut sink: impl FnMut(Event<T>) + Send + 'static,
) -> Handle {
    let handle = Handle::default();
    let flag = handle.stop.clone();
    std::thread::Builder::new()
        .name(format!("job: {title}"))
        .spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                work(&flag, &mut |u| sink(Event::Update(u)))
            }))
            .unwrap_or_else(|_| Err(PANICKED.into()));
            sink(Event::Done(r));
        })
        .expect("spawn a worker thread");
    handle
}

/// [`spawn`] with the events in a channel, for tests and front ends that
/// poll.
pub fn spawn_channel<T: Send + 'static>(
    title: &str,
    work: impl FnOnce(&AtomicBool, &mut dyn FnMut(Update)) -> Result<T> + Send + 'static,
) -> (Handle, mpsc::Receiver<Event<T>>) {
    let (tx, rx) = mpsc::channel();
    let h = spawn(title, work, move |e| {
        let _ = tx.send(e);
    });
    (h, rx)
}

/// Run `work` on a worker thread and hand its value to `done` (on the
/// worker thread). For short reads (probes, listings, previews), not jobs:
/// no updates, no cancel, no work log.
pub fn background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(T) + Send + 'static,
) {
    std::thread::spawn(move || done(work()));
}

/// The heading of a job's end notice: "TITLE finished" or "TITLE stopped".
pub fn end_heading(title: &str, ok: bool) -> String {
    if ok {
        format!("{title} finished")
    } else {
        format!("{title} stopped")
    }
}

/// How many jobs are running, for a close guard. Shared between threads.
#[derive(Clone, Debug, Default)]
pub struct Running(Arc<std::sync::atomic::AtomicUsize>);

impl Running {
    pub fn started(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    /// One job ended (never goes below zero).
    pub fn finished(&self) {
        // A compare-and-swap loop (fetch_update is deprecated on newer
        // toolchains, its successor is newer than our minimum Rust).
        let mut n = self.0.load(Ordering::Relaxed);
        while n > 0 {
            match self
                .0
                .compare_exchange_weak(n, n - 1, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(now) => n = now,
            }
        }
    }

    pub fn count(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    pub fn busy(&self) -> bool {
        self.count() > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn events<T>(rx: &mpsc::Receiver<Event<T>>) -> (Vec<Update>, Result<T>) {
        let mut ups = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(10)).expect("event") {
                Event::Update(u) => ups.push(u),
                Event::Done(r) => return (ups, r),
            }
        }
    }

    #[test]
    fn updates_then_one_result() {
        let (_h, rx) = spawn_channel("t", |_, up| {
            up(Update::Step("one".into()));
            up(Update::Fraction(Some(0.5), "half".into()));
            Ok(7)
        });
        let (ups, r) = events(&rx);
        assert_eq!(r, Ok(7));
        assert_eq!(ups.len(), 2);
        assert!(matches!(&ups[0], Update::Step(s) if s == "one"));
        // The sink is dropped after Done: the channel closes.
        assert!(rx.recv_timeout(Duration::from_secs(10)).is_err());
    }

    #[test]
    fn cancel_reaches_the_work() {
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (h, rx) = spawn_channel("t", move |stop, up| {
            go_rx.recv().map_err(|e| e.to_string())?;
            if stop.load(Ordering::Relaxed) {
                up(Update::Step("cancelled".into()));
                return Err("Cancelled".into());
            }
            Ok(())
        });
        assert!(!h.is_cancelled());
        h.clone().cancel();
        assert!(h.is_cancelled());
        go_tx.send(()).unwrap();
        let (ups, r) = events(&rx);
        assert_eq!(r, Err("Cancelled".to_string()));
        assert_eq!(ups.len(), 1);
    }

    #[test]
    fn a_panic_ends_the_job_with_an_error() {
        let (_h, rx) = spawn_channel::<()>("t", |_, _| panic!("boom"));
        let (_, r) = events(&rx);
        assert_eq!(r, Err(PANICKED.to_string()));
    }

    #[test]
    fn background_hands_over_the_value() {
        let (tx, rx) = mpsc::channel();
        background(|| 40 + 2, move |v| tx.send(v).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(42));
    }

    #[test]
    fn running_counts_and_never_underflows() {
        let r = Running::default();
        assert!(!r.busy());
        r.started();
        r.clone().started();
        assert_eq!(r.count(), 2);
        r.finished();
        r.finished();
        r.finished();
        assert_eq!(r.count(), 0);
        assert_eq!(end_heading("Backup", true), "Backup finished");
        assert_eq!(end_heading("Backup", false), "Backup stopped");
    }
}
