// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage-helper`: the privileged half of drive-state commands.
//!
//! drivesalvage never runs as root. Linux only lets a task with
//! CAP_SYS_RAWIO send SET CD SPEED, SET STREAMING and MODE SELECT through
//! SG_IO, so for `optical read --allow-drive-state` (and the apps) an
//! unprivileged drivesalvage starts this helper through polkit
//! (`pkexec`, action `org.drivesalvage.drive-state`) and sends it framed
//! requests over the helper's stdin; replies come on its stdout
//! (`drivesalvage_transport::helper::proto`).
//!
//! What the helper does, and nothing else:
//!
//! - It binds the optical drives named on its command line at start, by
//!   stable identity (the SCSI generic node, its sysfs device path, the
//!   SCSI peripheral type, INQUIRY vendor and product, and the unit serial
//!   number), and refuses block disks, tape drives (for now) and anything
//!   else ([`identity`]).
//! - It accepts only the drive-state requests of the protocol and checks each
//!   one itself, never trusting the client: the session's policy, the
//!   request's policy, the compile-time allow-list with every CDB field and
//!   the parameter list (the same validators the client uses), then the
//!   drive's identity again, then it sends through the same sealed
//!   transport, which checks everything once more ([`server`]).
//! - MODE SELECT is never forwarded: the client asks for a Read Retry Count;
//!   the helper reads page 01h and builds the command itself.
//! - It remembers what it changed and restores it when the client closes the
//!   channel or dies, after an idle timeout, or on SIGTERM ([`ledger`],
//!   [`session`]), with the same primitives as `optical read`'s own restore.
//! - It logs every privileged command to the journal with the syslog
//!   identifier `drivesalvage-helper` ([`log`]).
//! - Before it reads any request it drops every capability but
//!   CAP_SYS_RAWIO, sets no_new_privs, limits file system access to reading
//!   `/sys` (Landlock) and installs a seccomp filter (`harden`, Linux).
//!
//! Provenance: original code over `drivesalvage-transport`; Linux
//! capabilities(7), prctl(2), landlock(7), seccomp(2), sysfs-rules
//! (Documentation/admin-guide/sysfs-rules.rst), the journal's native
//! protocol (systemd.journal-fields(7), sd_journal_print(3) documentation),
//! pkexec(1) and polkit(8). The SCSI peripheral device types are from SPC-4
//! Table 49 (00h direct access block, 01h sequential access, 04h write
//! once, 05h CD/DVD).

#![forbid(unsafe_code)]

// The restore after a panic (`session::serve`, `Server::restore_all`)
// needs unwinding.
#[cfg(panic = "abort")]
compile_error!("drivesalvage-helper must be built with panic = \"unwind\": a panic has to unwind so the drives are still restored");

pub mod args;
pub mod identity;
pub mod ledger;
pub mod log;
pub mod server;
pub mod session;

#[cfg(target_os = "linux")]
pub mod harden;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod output;

#[cfg(test)]
mod tests;
