// SPDX-License-Identifier: GPL-3.0-or-later
//! Request handling: every check the helper makes before a command reaches a
//! drive, in this order, each one refusing before any I/O:
//!
//! 1. the channel was opened with Hello and the right protocol version;
//! 2. the device number names a bound drive that has not been disabled;
//! 3. the session's policy (from the command line) and the request's policy
//!    both are drive-state;
//! 4. the command is SET CD SPEED or SET STREAMING, and the allow-list
//!    accepts its CDB and parameter list under that policy (the client's own
//!    validators: `drivesalvage_transport::helper::validate_drive_state`);
//!    a Read Retry Count request passes the MODE SELECT policy check;
//! 5. the drive's identity, observed again now, equals the bound one; a
//!    mismatch disables the drive for the rest of the session.
//!
//! Only then is the command sent, through the sealed transport, which checks
//! the allow-list once more. MODE SELECT is built by the transport from the
//! page it reads itself.
//!
//! Provenance: original code.

use drivesalvage_core::Policy;
use drivesalvage_transport::drivestate::{self, SpeedMethod, Ua};
use drivesalvage_transport::helper::proto::{
    self, policy_from_wire, Request, Response, WireError, PROTOCOL_VERSION,
};
use drivesalvage_transport::helper::{validate_drive_state, validate_retry_count};
use drivesalvage_transport::{MmcCommand, Transport};

use crate::identity::Identity;
use crate::ledger::{Ledger, Restored};
use crate::log::{Limited, Log, Priority};

/// Observes a drive's identity again (sysfs and INQUIRY).
pub type Probe<T> = Box<dyn FnMut(&mut T) -> Result<Identity, String>>;

/// A drive the helper serves.
pub struct Bound<T: Transport> {
    pub dev: T,
    pub identity: Identity,
    probe: Probe<T>,
    pub ledger: Ledger,
    disabled: Option<String>,
}

impl<T: Transport> Bound<T> {
    pub fn new(dev: T, identity: Identity, probe: Probe<T>) -> Bound<T> {
        Bound {
            dev,
            identity,
            probe,
            ledger: Ledger::default(),
            disabled: None,
        }
    }

    /// Why the drive is refused from now on, if it is.
    pub fn disabled(&self) -> Option<&str> {
        self.disabled.as_deref()
    }

    /// Observes the identity again and compares it with the bound one.
    fn recheck(&mut self) -> Result<(), WireError> {
        if let Some(why) = &self.disabled {
            return Err(WireError::DeviceChanged(why.clone()));
        }
        match (self.probe)(&mut self.dev) {
            Ok(now) if now == self.identity => Ok(()),
            Ok(now) => {
                let why = format!(
                    "{}: {}",
                    self.identity.label(),
                    self.identity.difference(&now)
                );
                self.disabled = Some(why.clone());
                Err(WireError::DeviceChanged(why))
            }
            Err(e) => Err(WireError::Refused(format!(
                "cannot verify {}: {e}; nothing was sent",
                self.identity.label()
            ))),
        }
    }
}

/// Whether the session goes on after a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// Protocol violation or version mismatch: restore and exit.
    Close,
}

/// The helper's state for one client.
pub struct Server<T: Transport> {
    devices: Vec<Bound<T>>,
    policy: Policy,
    greeted: bool,
    log: Limited,
    /// Who asked (for the log): the polkit subject's uid, when known.
    client: String,
}

fn refused(s: impl Into<String>) -> Response {
    Response::Error(WireError::Refused(s.into()))
}

impl<T: Transport> Server<T> {
    pub fn new(devices: Vec<Bound<T>>, policy: Policy, log: Box<dyn Log>, client: String) -> Self {
        Server {
            devices,
            policy,
            greeted: false,
            log: Limited::new(log),
            client,
        }
    }

    pub fn devices(&self) -> &[Bound<T>] {
        &self.devices
    }

    pub fn devices_mut(&mut self) -> &mut [Bound<T>] {
        &mut self.devices
    }

    /// Whether any drive has a change to restore.
    pub fn dirty(&self) -> bool {
        self.devices.iter().any(|b| b.ledger.is_dirty())
    }

    /// Writes a routine log entry (coalesced and rate-limited).
    pub fn log(&mut self, prio: Priority, msg: &str, fields: &[(&str, String)]) {
        self.log.routine(prio, msg, fields);
    }

    /// Writes an entry that is never held back (restores, the session's end).
    pub fn log_essential(&mut self, prio: Priority, msg: &str, fields: &[(&str, String)]) {
        self.log.essential(prio, msg, fields);
    }

    /// Handles one request payload.
    pub fn handle_frame(&mut self, payload: &[u8]) -> (Response, Flow) {
        match Request::decode(payload) {
            Ok(r) => self.handle(r),
            Err(e) => {
                let client = self.client.clone();
                self.log(
                    Priority::Warning,
                    &format!("protocol violation, closing: {e}"),
                    &[("DS_CLIENT", client)],
                );
                (
                    Response::Error(WireError::BadRequest(format!("malformed request: {e}"))),
                    Flow::Close,
                )
            }
        }
    }

    /// Handles one decoded request.
    pub fn handle(&mut self, r: Request) -> (Response, Flow) {
        if let Request::Hello { version } = r {
            if self.greeted {
                return (refused("Hello was already sent"), Flow::Close);
            }
            if version != PROTOCOL_VERSION {
                let client = self.client.clone();
                self.log(
                    Priority::Warning,
                    &format!("client speaks protocol {version}, the helper {PROTOCOL_VERSION}"),
                    &[("DS_CLIENT", client)],
                );
                return (
                    Response::Hello {
                        version: PROTOCOL_VERSION,
                        devices: Vec::new(),
                    },
                    Flow::Close,
                );
            }
            self.greeted = true;
            let devices = self.devices.iter().map(|b| b.identity.info()).collect();
            return (
                Response::Hello {
                    version: PROTOCOL_VERSION,
                    devices,
                },
                Flow::Continue,
            );
        }
        if !self.greeted {
            return (refused("the channel must start with Hello"), Flow::Close);
        }
        let resp = match r {
            Request::Hello { .. } => unreachable!("handled above"),
            Request::DriveState {
                device,
                policy,
                cdb,
                data,
            } => self.drive_state(device, policy, &cdb, &data),
            Request::SetRetryCount {
                device,
                policy,
                count,
            } => self.retry_count(device, policy, count),
            Request::Restore { device } => self.restore_one(device),
        };
        (resp, Flow::Continue)
    }

    /// The effective policy of a request: drive-state only when both the
    /// session and the request say so.
    fn policy_of(&self, wire: u8) -> Result<Policy, String> {
        let req = policy_from_wire(wire).ok_or_else(|| format!("unknown policy byte {wire}"))?;
        if self.policy != Policy::ReadOnlyWithDriveState {
            return Err(format!(
                "drive-state commands are not enabled for this session (policy {:?})",
                self.policy
            ));
        }
        if req != Policy::ReadOnlyWithDriveState {
            return Err(format!(
                "the request's policy {req:?} does not permit drive-state commands"
            ));
        }
        Ok(req)
    }

    fn device_index(&self, device: u8) -> Result<usize, Response> {
        let i = usize::from(device);
        if i < self.devices.len() {
            Ok(i)
        } else {
            Err(refused(format!(
                "no device {device}: the helper was started for {} drive(s)",
                self.devices.len()
            )))
        }
    }

    fn refusal(&mut self, i: Option<usize>, what: &str, why: &str) -> Response {
        let mut fields = vec![
            ("DS_CLIENT", self.client.clone()),
            ("DS_CDB", what.to_string()),
        ];
        if let Some(b) = i.and_then(|i| self.devices.get(i)) {
            fields.push(("DS_DEVICE", b.identity.label()));
        }
        self.log.routine(
            Priority::Warning,
            &format!("refused {what}: {why}"),
            &fields,
        );
        refused(why)
    }

    fn drive_state(&mut self, device: u8, policy: u8, cdb: &[u8], data: &[u8]) -> Response {
        let i = match self.device_index(device) {
            Ok(i) => i,
            Err(r) => return r,
        };
        let Some(cmd) = MmcCommand::from_cdb(cdb) else {
            return self.refusal(Some(i), "CDB", "not a 6, 10, 12 or 16-byte CDB");
        };
        let opname = format!("opcode {:02x}h", cmd.opcode());
        let p = match self.policy_of(policy) {
            Ok(p) => p,
            Err(why) => return self.refusal(Some(i), &opname, &why),
        };
        let Some(method) = SpeedMethod::of_opcode(cmd.opcode()) else {
            return self.refusal(
                Some(i),
                &opname,
                "only SET CD SPEED and SET STREAMING are accepted as commands (the Read Retry \
                 Count has its own request)",
            );
        };
        let name = match validate_drive_state(p, &cmd, data) {
            Ok(n) => n,
            Err(e) => return self.refusal(Some(i), &opname, &e.to_string()),
        };
        if let Err(e) = self.devices[i].recheck() {
            let why = e.to_string();
            self.refusal(Some(i), name, &why);
            return Response::Error(e);
        }
        let b = &mut self.devices[i];
        let default = method.is_default_request(cmd.cdb(), data);
        let r = b.dev.mmc_drive_state(p, &cmd, data);
        b.ledger.speed_request(method, default, r.is_ok());
        let label = b.identity.label();
        let result = match &r {
            Ok(_) => "ok".to_string(),
            Err(e) => e.to_string(),
        };
        let fields = [
            ("DS_CLIENT", self.client.clone()),
            ("DS_DEVICE", label.clone()),
            ("DS_CDB", name.to_string()),
            ("DS_CDB_BYTES", hex(cmd.cdb())),
            ("DS_DATA_BYTES", hex(data)),
            ("DS_RESULT", result.clone()),
        ];
        self.log.routine(
            Priority::Notice,
            &format!("{name} on {label}: {result}"),
            &fields,
        );
        match r {
            Ok(o) => Response::Done {
                transferred: u32::try_from(o.transferred).unwrap_or(u32::MAX),
                recovered: o.recovered,
            },
            Err(e) => Response::Error(WireError::from_transport(&e)),
        }
    }

    fn retry_count(&mut self, device: u8, policy: u8, count: u8) -> Response {
        const NAME: &str = "MODE SELECT (10)";
        let i = match self.device_index(device) {
            Ok(i) => i,
            Err(r) => return r,
        };
        let p = match self.policy_of(policy).and_then(|p| {
            validate_retry_count(p)
                .map(|()| p)
                .map_err(|e| e.to_string())
        }) {
            Ok(p) => p,
            Err(why) => return self.refusal(Some(i), NAME, &why),
        };
        if let Err(e) = self.devices[i].recheck() {
            let why = e.to_string();
            self.refusal(Some(i), NAME, &why);
            return Response::Error(e);
        }
        let b = &mut self.devices[i];
        if b.ledger.original_page().is_none() {
            match drivestate::read_page_01(&mut b.dev, Ua::Fail) {
                Ok(page) => b.ledger.keep_original_page(page),
                Err(e) => {
                    let why = format!(
                        "page 01h could not be read before the change ({e}); nothing was sent, \
                         since it could not be restored"
                    );
                    return self.refusal(Some(i), NAME, &why);
                }
            }
        }
        let r = b.dev.mmc_set_read_retry_count(p, count);
        b.ledger.retry_request(count, r.is_ok());
        let label = b.identity.label();
        let result = match &r {
            Ok(c) if c.sent => format!("read retry count {} -> {count}", c.previous),
            Ok(_) => format!("read retry count already {count}: nothing sent"),
            Err(e) => e.to_string(),
        };
        let fields = [
            ("DS_CLIENT", self.client.clone()),
            ("DS_DEVICE", label.clone()),
            ("DS_CDB", NAME.to_string()),
            ("DS_RETRY_COUNT", count.to_string()),
            ("DS_RESULT", result.clone()),
        ];
        self.log.routine(
            Priority::Notice,
            &format!("{NAME} (page 01h) on {label}: {result}"),
            &fields,
        );
        match r {
            Ok(c) => Response::RetryCount {
                previous: c.previous,
                sent: c.sent,
                before: c.before,
            },
            Err(e) => Response::Error(WireError::from_transport(&e)),
        }
    }

    /// Restores drive `i` after checking it is still the bound drive.
    fn restore_index(&mut self, i: usize, why: &str, client_asked: bool) -> Restored {
        if !self.devices[i].ledger.is_dirty() {
            return Restored {
                ok: true,
                lines: Vec::new(),
            };
        }
        let r = match self.devices[i].recheck() {
            Ok(()) => {
                let b = &mut self.devices[i];
                b.ledger.restore(&mut b.dev)
            }
            Err(e) => Restored {
                ok: false,
                lines: vec![format!(
                    "not restored: the drive could not be verified ({e}); nothing was sent to it"
                )],
            },
        };
        let label = self.devices[i].identity.label();
        let report = r.lines.join("; ");
        let fields = [
            ("DS_CLIENT", self.client.clone()),
            ("DS_DEVICE", label.clone()),
            ("DS_REASON", why.to_string()),
            ("DS_RESULT", report.clone()),
        ];
        let prio = if r.ok {
            Priority::Notice
        } else {
            Priority::Err
        };
        let msg = format!(
            "restore of {label} ({why}): {}",
            if r.ok { "done" } else { "FAILED" }
        );
        // A restore the client asked for and that worked is routine (a
        // client could ask for many); a failed one, and every restore at
        // the end of the session, is always logged.
        if client_asked && r.ok {
            self.log.routine(prio, &msg, &fields);
        } else {
            self.log.essential(prio, &msg, &fields);
        }
        r
    }

    fn restore_one(&mut self, device: u8) -> Response {
        let i = match self.device_index(device) {
            Ok(i) => i,
            Err(r) => return r,
        };
        let r = self.restore_index(i, "the client asked", true);
        Response::Restored {
            ok: r.ok,
            report: r.lines.join("; "),
        }
    }

    /// Restores every drive with changes (the end of the session). Returns
    /// whether all are back.
    /// A panic while restoring one drive does not skip the others.
    pub fn restore_all(&mut self, why: &str) -> bool {
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let mut ok = true;
        for i in 0..self.devices.len() {
            match catch_unwind(AssertUnwindSafe(|| self.restore_index(i, why, false).ok)) {
                Ok(done) => ok &= done,
                Err(_) => {
                    ok = false;
                    let label = self.devices[i].identity.label();
                    self.log_essential(
                        Priority::Err,
                        &format!("restore of {label} ({why}): FAILED (internal error)"),
                        &[],
                    );
                }
            }
        }
        ok
    }
}

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The largest reply the server sends (for the session's writer).
pub const MAX_REPLY: usize = proto::MAX_RESPONSE;
