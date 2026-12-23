// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage-helper`: see the library documentation (`src/lib.rs`) and
//! docs/HELPER.md. Started by drivesalvage through pkexec; never by hand.
//!
//! Exit status: 0 when the session ended and every drive is back as it was
//! (or was never changed), 1 when a restore failed, the client broke the
//! protocol or the helper panicked (after the restore), 2 when the helper
//! could not start (bad arguments, not root, a drive refused, hardening not
//! available).
//!
//! Provenance: original code.

#![forbid(unsafe_code)]

use std::process::ExitCode;

#[cfg(target_os = "linux")]
fn main() -> ExitCode {
    linux_main::run()
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("drivesalvage-helper: Linux only");
    ExitCode::from(2)
}

#[cfg(target_os = "linux")]
mod linux_main {
    use std::process::ExitCode;
    use std::time::Duration;

    use drivesalvage_helper::args::{self, Parsed, USAGE};
    use drivesalvage_helper::harden;
    use drivesalvage_helper::linux::bind_all;
    use drivesalvage_helper::log::{Log, Priority, SystemLog};
    use drivesalvage_helper::output::{check_channel, set_nonblocking, TimedWriter, WRITE_TIMEOUT};
    use drivesalvage_helper::server::Server;
    use drivesalvage_helper::session;

    use std::os::fd::AsFd;

    fn fail(log: &mut SystemLog, msg: &str) -> ExitCode {
        use drivesalvage_transport::helper::proto::{write_frame, Response, WireError};
        use std::io::IsTerminal;
        log.log(Priority::Err, &format!("not started: {msg}"), &[]);
        eprintln!("drivesalvage-helper: {msg}");
        // The client reads one reply to its Hello: give it the reason (not
        // on a terminal, when someone runs the helper by hand).
        let mut out = std::io::stdout();
        if !out.is_terminal() {
            let r = Response::Error(WireError::Refused(format!("not started: {msg}")));
            let _ = write_frame(&mut out, &r.encode());
        }
        ExitCode::from(2)
    }

    pub fn run() -> ExitCode {
        // Single-threaded here: the environment can be cleared safely.
        let uid = harden::clear_env();
        let client = uid.map_or_else(
            || "unknown (not started by pkexec)".into(),
            |u| format!("uid {u}"),
        );
        let mut log = SystemLog::open();
        let a = match args::parse(std::env::args_os().skip(1)) {
            Ok(Parsed::Run(a)) => a,
            Ok(Parsed::Version) => {
                println!("drivesalvage-helper {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            Ok(Parsed::Help) => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            Err(e) => return fail(&mut log, &format!("{e}\n{USAGE}")),
        };
        if !harden::is_root() {
            return fail(
                &mut log,
                "must run as root, started through pkexec (polkit action \
                 org.drivesalvage.drive-state)",
            );
        }
        let bound = match bind_all(&a.devices) {
            Ok(b) => b,
            Err(e) => return fail(&mut log, &e),
        };
        // The reply channel, taken before seccomp (no dup afterwards): two
        // pipes or sockets, stdout non-blocking so no write can hold the
        // session (output.rs).
        let dup = |fd: std::os::fd::BorrowedFd<'_>| {
            fd.try_clone_to_owned()
                .map(std::fs::File::from)
                .map_err(|e| e.to_string())
        };
        let stdout = match dup(std::io::stdout().as_fd()) {
            Ok(f) => f,
            Err(e) => return fail(&mut log, &format!("stdout: {e}")),
        };
        let channel = dup(std::io::stdin().as_fd())
            .and_then(|stdin| stdin.metadata().map_err(|e| e.to_string()))
            .and_then(|i| {
                let o = stdout.metadata().map_err(|e| e.to_string())?;
                check_channel(&i, &o)
            })
            .and_then(|()| set_nonblocking(&stdout).map_err(|e| format!("stdout: {e}")));
        if let Err(e) = channel {
            return fail(&mut log, &e);
        }
        let mut status = match harden::SelfStatus::open() {
            Ok(s) => s,
            Err(e) => return fail(&mut log, &e),
        };
        let new_session = match harden::isolate_signals() {
            Ok(n) => n,
            Err(e) => return fail(&mut log, &e),
        };
        if let Err(e) = harden::drop_capabilities() {
            return fail(&mut log, &e);
        }
        let landlock = match harden::restrict_filesystem() {
            Ok(s) => s,
            Err(e) => return fail(&mut log, &e),
        };
        let (tx, inbox) = session::inbox();
        harden::spawn_signal_thread(tx.clone(), inbox.stop.clone());
        session::spawn_reader(std::io::stdin(), tx);
        if let Err(e) = harden::install_seccomp() {
            return fail(&mut log, &e);
        }
        let h = match status.read() {
            Ok(h) => h,
            Err(e) => return fail(&mut log, &e),
        };
        if !h.minimal() || h.seccomp != 2 {
            return fail(&mut log, &format!("hardening incomplete: {h:?}"));
        }
        let drives: Vec<String> = bound.iter().map(|b| b.identity.label()).collect();
        log.log(
            Priority::Notice,
            &format!(
                "started for {client}: {} (capabilities: CAP_SYS_RAWIO only, no_new_privs, \
                 seccomp, {landlock}{})",
                drives.join(", "),
                if new_session { ", own session" } else { "" }
            ),
            &[
                ("DS_CLIENT", client.clone()),
                ("DS_LOG", log.target().into()),
            ],
        );
        let mut server = Server::new(bound, a.policy, Box::new(log), client);
        let mut out = TimedWriter::new(stdout, WRITE_TIMEOUT, inbox.stop.clone());
        let outcome = session::serve(
            &mut server,
            &inbox,
            &mut out,
            Duration::from_secs(u64::from(a.idle_timeout_s)),
        );
        ExitCode::from(outcome.exit_code())
    }
}
