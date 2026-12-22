// SPDX-License-Identifier: GPL-3.0-or-later
//! Ctrl-C / SIGTERM / SIGHUP handling for imaging runs: the first signal sets a
//! stop flag, the engine notices it between two reads, saves the mapfile and
//! returns. A second signal gets the default action (the process ends at once;
//! the last saved mapfile is still consistent, see [`crate::engine`]).
//!
//! This is the only module of the crate with `unsafe` code: the standard library
//! has no signal API, so `sigaction(2)` is called through `libc`. The handler only
//! stores to two atomics, which is async-signal-safe.
//!
//! # Provenance
//!
//! Linux man pages `sigaction(2)` (`SA_RESTART`, `SA_RESETHAND`), `signal-safety(7)`
//! and `kill(2)`. The GNU ddrescue manual (chapter 6, exit status) says an
//! interrupted ddrescue updates the mapfile and then terminates; the CLI does the
//! same and exits with 128 + the signal number.

#![allow(unsafe_code)]

use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    SIGNAL.store(sig, Ordering::SeqCst);
    STOP.store(true, Ordering::SeqCst);
}

/// The signals that stop a run.
pub const STOP_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Install the handler for SIGINT, SIGTERM and SIGHUP and return the stop flag.
/// `SA_RESTART` keeps reads and writes going; `SA_RESETHAND` makes a second
/// signal act as if no handler were installed.
pub fn install() -> io::Result<&'static AtomicBool> {
    for sig in STOP_SIGNALS {
        // SAFETY: `libc::sigaction` is a plain C struct for which all-zero bytes
        // are a valid (empty) value.
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
        // SAFETY: `sa.sa_mask` is a valid, writable sigset_t owned by `sa`.
        unsafe { libc::sigemptyset(&mut sa.sa_mask) };
        // SAFETY: `sa` is fully initialised and outlives the call; the handler is
        // an `extern "C" fn(c_int)` that only touches atomics (async-signal-safe);
        // a null old-action pointer is allowed.
        let rc = unsafe { libc::sigaction(sig, &sa, std::ptr::null_mut()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(&STOP)
}

/// The stop flag (set by the handler once installed).
pub fn stop_flag() -> &'static AtomicBool {
    &STOP
}

/// The signal that set the stop flag, if any.
pub fn received() -> Option<i32> {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => None,
        s => Some(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sigterm_sets_the_flag_once() {
        let flag = install().unwrap();
        assert!(!flag.load(Ordering::SeqCst));
        // SAFETY: sending SIGTERM to our own process; the handler installed
        // above catches it (and SA_RESETHAND restores the default afterwards).
        let rc = unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        assert_eq!(rc, 0);
        for _ in 0..1000 {
            if flag.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(flag.load(Ordering::SeqCst));
        assert_eq!(received(), Some(libc::SIGTERM));
        // Put the handlers back so a stray signal later in the test run does not
        // kill the test binary.
        install().unwrap();
    }
}
