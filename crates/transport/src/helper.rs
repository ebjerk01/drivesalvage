// SPDX-License-Identifier: GPL-3.0-or-later
//! Drive-state commands without running drivesalvage as root: the client side
//! of `drivesalvage-helper` (crate `crates/helper`).
//!
//! Linux sends SET CD SPEED, SET STREAMING and MODE SELECT through SG_IO only
//! for a task with CAP_SYS_RAWIO: the kernel checks the capability of the
//! calling task, so a descriptor passed from a root process does not help.
//! [`HelperTransport`] therefore keeps every read on the caller's own
//! unprivileged descriptor and hands only the drive-state commands to a small
//! helper started through polkit (`pkexec`), over the helper's stdin and
//! stdout ([`proto`]).
//!
//! - The client still checks every command against the allow-list and the
//!   policy first (the [`Transport`] provided methods); the helper checks it
//!   all again, never trusting the client.
//! - A MODE SELECT is never sent as bytes: the client asks for a Read Retry
//!   Count and the helper reads page 01h and builds the MODE SELECT itself.
//! - When the process already has CAP_SYS_RAWIO (root), no helper is started:
//!   [`HelperTransport::direct`] sends everything itself, as before.
//!
//! Provenance: original code; Linux capabilities(7) and pkexec(1) for the
//! privilege model and the launcher.

pub mod proto;

use std::ffi::OsString;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use drivesalvage_core::{Effect, Policy};

use crate::ata::{AtaCommand, AtaOutcome};
use crate::mmc::{self, MmcCommand, MmcOutcome};
use crate::nvme::{NvmeAdminCommand, NvmeOutcome};
use crate::sealed::Checked;
use crate::{Transport, TransportError};

pub use proto::{DeviceInfo, Request, Response, WireError};

/// Where the packages install the helper.
pub const HELPER_PATH: &str = "/usr/libexec/drivesalvage/drivesalvage-helper";
/// The polkit action the helper runs under (`packaging/polkit/`).
pub const POLKIT_ACTION: &str = "org.drivesalvage.drive-state";
/// pkexec, by absolute path: never looked up in PATH, so a program earlier
/// in PATH cannot pose as the polkit prompt.
pub const PKEXEC: &str = "/usr/bin/pkexec";
/// Overrides the launcher in debug builds only (tests): the whole command
/// line, split at whitespace, for example `sudo -n /path/to/drivesalvage-helper`.
/// The helper's own arguments are appended. Release builds ignore it, so the
/// environment cannot put a lookalike authorization prompt in front of the
/// user.
pub const LAUNCHER_ENV: &str = "DRIVESALVAGE_HELPER";

/// CAP_SYS_RAWIO, capabilities(7).
const CAP_SYS_RAWIO: u32 = 17;

/// Whether this process has CAP_SYS_RAWIO in its effective set (normally:
/// runs as root), read from `/proc/self/status`. Without it Linux refuses
/// drive-state commands, and [`HelperTransport::auto`] starts the helper.
pub fn has_raw_io() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| cap_eff(&s))
        .is_some_and(|c| c & (1 << CAP_SYS_RAWIO) != 0)
}

/// The `CapEff:` mask of a `/proc/PID/status` text.
pub fn cap_eff(status: &str) -> Option<u64> {
    status
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
}

/// How the helper is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launcher {
    argv: Vec<OsString>,
}

impl Launcher {
    /// `/usr/bin/pkexec /usr/libexec/drivesalvage/drivesalvage-helper`:
    /// polkit asks for authorization (action [`POLKIT_ACTION`]).
    pub fn pkexec() -> Launcher {
        Launcher {
            argv: vec![PKEXEC.into(), HELPER_PATH.into()],
        }
    }

    /// [`Launcher::pkexec`]; in debug builds [`LAUNCHER_ENV`] when it is set
    /// and not empty.
    pub fn from_env() -> Launcher {
        #[cfg(debug_assertions)]
        if let Ok(v) = std::env::var(LAUNCHER_ENV) {
            if !v.trim().is_empty() {
                return Launcher {
                    argv: v.split_whitespace().map(OsString::from).collect(),
                };
            }
        }
        Launcher::pkexec()
    }

    /// An explicit command line (program first).
    pub fn new(argv: Vec<OsString>) -> Launcher {
        Launcher { argv }
    }

    fn is_pkexec(&self) -> bool {
        self.argv
            .first()
            .and_then(|p| Path::new(p).file_name())
            .is_some_and(|n| n == "pkexec")
    }

    fn describe(&self) -> String {
        self.argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Validates a drive-state command exactly as [`Transport::mmc_drive_state`]
/// does, without sending anything: the allow-list entry, `policy`, every CDB
/// field and the parameter list (MODE SELECT is refused: it has its own
/// request). Returns the entry's name. The helper runs this before it
/// touches the drive; the send checks everything again.
pub fn validate_drive_state(
    policy: Policy,
    cmd: &MmcCommand,
    data: &[u8],
) -> Result<&'static str, TransportError> {
    let proof =
        crate::allow_mmc::check_mmc_out(crate::allow_mmc::MMC_ALLOW_LIST, policy, cmd, data, None)?;
    Ok(proof.entry().name)
}

/// Whether `policy` permits MODE SELECT (10) of page 01h, checked before any
/// I/O as [`Transport::mmc_set_read_retry_count`] does.
pub fn validate_retry_count(policy: Policy) -> Result<(), TransportError> {
    crate::allow_mmc::check_policy(
        crate::allow_mmc::MMC_ALLOW_LIST,
        policy,
        mmc::OP_MODE_SELECT10,
    )
}

/// A drive for the helper: the node the user chose and its INQUIRY name
/// ("VENDOR PRODUCT"), which the helper checks and polkit shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperDevice {
    pub path: PathBuf,
    pub model: String,
}

impl HelperDevice {
    /// Reads the drive's INQUIRY name through `dev` (an unprivileged read).
    pub fn identify<T: Transport + ?Sized>(
        dev: &mut T,
        path: &Path,
    ) -> Result<HelperDevice, TransportError> {
        let mut buf = [0u8; 96];
        let out = dev.mmc_in(&MmcCommand::inquiry(96), &mut buf)?;
        let inq = drivesalvage_core::mmc::parse_inquiry(&buf[..out.transferred])
            .map_err(|e| TransportError::BadRequest(format!("INQUIRY: {e}")))?;
        Ok(HelperDevice {
            path: path.to_path_buf(),
            model: model_name(&inq.vendor, &inq.product),
        })
    }
}

/// "VENDOR PRODUCT" as the helper compares it: the two INQUIRY fields with
/// runs of whitespace collapsed.
pub fn model_name(vendor: &str, product: &str) -> String {
    format!("{vendor} {product}")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A running helper and its channel.
pub struct HelperClient {
    child: Option<Child>,
    reader: Box<dyn Read + Send>,
    writer: Option<Box<dyn Write + Send>>,
    devices: Vec<DeviceInfo>,
    launcher: String,
}

impl std::fmt::Debug for HelperClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperClient")
            .field("launcher", &self.launcher)
            .field("devices", &self.devices)
            .finish()
    }
}

fn helper_gone(launcher: &str, why: &str) -> TransportError {
    TransportError::Io(io::Error::new(
        io::ErrorKind::BrokenPipe,
        format!("drivesalvage-helper ({launcher}) is gone: {why}"),
    ))
}

impl HelperClient {
    /// Starts the helper for `devices` with `launcher` and greets it. With
    /// pkexec this is where polkit asks for authorization. `idle_timeout_s`
    /// overrides the helper's default.
    pub fn spawn(
        launcher: &Launcher,
        devices: &[HelperDevice],
        idle_timeout_s: Option<u32>,
    ) -> Result<HelperClient, String> {
        let Some((program, pre)) = launcher.argv.split_first() else {
            return Err(format!("{LAUNCHER_ENV} is empty"));
        };
        if launcher.is_pkexec() && !Path::new(HELPER_PATH).exists() {
            return Err(format!(
                "drive settings need root (CAP_SYS_RAWIO), and drivesalvage-helper is not \
                 installed ({HELPER_PATH}); install the drivesalvage package, or run as root"
            ));
        }
        let mut cmd = Command::new(program);
        cmd.args(pre).arg("--policy").arg("drive-state");
        for d in devices {
            cmd.arg("--device")
                .arg(&d.path)
                .arg("--model")
                .arg(&d.model);
        }
        if let Some(s) = idle_timeout_s {
            cmd.arg("--idle-timeout").arg(s.to_string());
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let desc = launcher.describe();
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound && launcher.is_pkexec() {
                "drive settings need root (CAP_SYS_RAWIO), and pkexec (polkit) is not installed; \
                 install it (Debian/Ubuntu: pkexec), or run as root"
                    .to_string()
            } else {
                format!("cannot start drivesalvage-helper ({desc}): {e}")
            }
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("cannot connect to drivesalvage-helper".into());
        };
        let mut c = HelperClient {
            child: Some(child),
            reader: Box::new(BufReader::new(stdout)),
            writer: Some(Box::new(stdin)),
            devices: Vec::new(),
            launcher: desc,
        };
        match c.hello() {
            Ok(()) => Ok(c),
            Err(e) => {
                let status = c.close();
                Err(start_failure(launcher, &e, status))
            }
        }
    }

    /// A client over an existing channel (tests, or a helper started some
    /// other way); greets the helper.
    pub fn over(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
    ) -> Result<HelperClient, TransportError> {
        let mut c = HelperClient {
            child: None,
            reader,
            writer: Some(writer),
            devices: Vec::new(),
            launcher: "channel".into(),
        };
        c.hello()?;
        Ok(c)
    }

    fn hello(&mut self) -> Result<(), TransportError> {
        match self.request(&Request::Hello {
            version: proto::PROTOCOL_VERSION,
        })? {
            Response::Hello { version, devices } if version == proto::PROTOCOL_VERSION => {
                self.devices = devices;
                Ok(())
            }
            Response::Hello { version, .. } => Err(TransportError::BadRequest(format!(
                "drivesalvage-helper speaks protocol {version}, this drivesalvage {}; install \
                 matching versions",
                proto::PROTOCOL_VERSION
            ))),
            Response::Error(e) => Err(e.into_transport()),
            other => Err(TransportError::BadRequest(format!(
                "drivesalvage-helper: unexpected reply {other:?}"
            ))),
        }
    }

    /// The devices the helper bound, in the order given.
    pub fn devices(&self) -> &[DeviceInfo] {
        &self.devices
    }

    /// Sends one request and reads its reply. An error reply is returned as
    /// `Ok(Response::Error)`; `Err` means the channel failed.
    pub fn request(&mut self, req: &Request) -> Result<Response, TransportError> {
        let w = self
            .writer
            .as_mut()
            .ok_or_else(|| helper_gone(&self.launcher, "the channel is closed"))?;
        // A helper that refused to start leaves one error frame and exits;
        // read it even when the request could not be written.
        let written = proto::write_frame(w, &req.encode());
        match proto::read_frame(&mut self.reader, proto::MAX_RESPONSE) {
            Ok(None) | Err(_) if written.is_err() => Err(helper_gone(
                &self.launcher,
                &written.err().map(|e| e.to_string()).unwrap_or_default(),
            )),
            Ok(Some(f)) => Response::decode(&f).map_err(|e| {
                TransportError::BadRequest(format!("drivesalvage-helper: bad reply: {e}"))
            }),
            Ok(None) => Err(helper_gone(&self.launcher, "it closed the channel")),
            Err(e) => Err(helper_gone(&self.launcher, &e.to_string())),
        }
    }

    /// Asks the helper to undo every change on `device` now. Returns whether
    /// it was verified and the helper's report.
    pub fn restore(&mut self, device: u8) -> Result<(bool, String), TransportError> {
        match self.request(&Request::Restore { device })? {
            Response::Restored { ok, report } => Ok((ok, report)),
            Response::Error(e) => Err(e.into_transport()),
            other => Err(TransportError::BadRequest(format!(
                "drivesalvage-helper: unexpected reply {other:?}"
            ))),
        }
    }

    /// Closes the channel; the helper restores the drives and exits. Waits
    /// for it and returns its exit status (`None` without a child process).
    pub fn close(&mut self) -> Option<std::process::ExitStatus> {
        self.writer = None;
        self.child.take().and_then(|mut c| c.wait().ok())
    }
}

impl Drop for HelperClient {
    fn drop(&mut self) {
        self.close();
    }
}

/// Why the helper did not start, from its exit status (pkexec(1): 126 when the
/// authorization dialog was dismissed, 127 when not authorized or the
/// program could not run).
fn start_failure(
    launcher: &Launcher,
    e: &TransportError,
    status: Option<std::process::ExitStatus>,
) -> String {
    let code = status.and_then(|s| s.code());
    let why = match (launcher.is_pkexec(), code) {
        (true, Some(126)) => "the polkit authorization was dismissed".to_string(),
        (true, Some(127)) => format!(
            "polkit did not authorize it (action {POLKIT_ACTION}; needs an administrator in an \
             active local session) or the helper could not run"
        ),
        _ => match e {
            // The helper's own reason (it refused to start).
            TransportError::BadRequest(s) => s.clone(),
            TransportError::Io(io) => match code {
                Some(c) => format!("{io} (exit status {c})"),
                None => format!("{io} (killed by a signal)"),
            },
            e => e.to_string(),
        },
    };
    format!(
        "drive settings need root (CAP_SYS_RAWIO) and drivesalvage-helper did not start: {why}; \
         nothing was changed"
    )
}

/// A transport that reads through `inner` (the caller's own, unprivileged
/// descriptor) and sends drive-state commands through `drivesalvage-helper`,
/// or through `inner` when no helper is needed ([`HelperTransport::direct`]).
#[derive(Debug)]
pub struct HelperTransport<T: Transport> {
    inner: T,
    helper: Option<(HelperClient, u8)>,
}

impl<T: Transport> HelperTransport<T> {
    /// Everything through `inner` (the process has CAP_SYS_RAWIO, or no
    /// drive-state command will be sent).
    pub fn direct(inner: T) -> HelperTransport<T> {
        HelperTransport {
            inner,
            helper: None,
        }
    }

    /// Drive-state commands through `client`'s device number `device`.
    pub fn with_helper(inner: T, client: HelperClient, device: u8) -> HelperTransport<T> {
        HelperTransport {
            inner,
            helper: Some((client, device)),
        }
    }

    /// [`HelperTransport::direct`] when `drive_state` is false or this process
    /// has CAP_SYS_RAWIO; otherwise starts the helper for the drive at `path`
    /// (polkit asks for authorization) with [`Launcher::from_env`].
    pub fn auto(
        mut inner: T,
        path: &Path,
        drive_state: bool,
    ) -> Result<HelperTransport<T>, String> {
        if !drive_state || has_raw_io() {
            return Ok(HelperTransport::direct(inner));
        }
        let d = HelperDevice::identify(&mut inner, path)
            .map_err(|e| format!("cannot identify {}: {e}", path.display()))?;
        let client = HelperClient::spawn(&Launcher::from_env(), &[d], None)?;
        Ok(HelperTransport::with_helper(inner, client, 0))
    }

    /// Whether drive-state commands go through the helper.
    pub fn uses_helper(&self) -> bool {
        self.helper.is_some()
    }

    /// The helper's view of the drive, when one is used.
    pub fn helper_device(&self) -> Option<&DeviceInfo> {
        self.helper
            .as_ref()
            .and_then(|(c, d)| c.devices().get(usize::from(*d)))
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Asks the helper to restore the drive now (no-op without a helper).
    pub fn restore(&mut self) -> Result<(bool, String), TransportError> {
        match &mut self.helper {
            Some((c, d)) => c.restore(*d),
            None => Ok((true, String::new())),
        }
    }

    /// The inner transport; closing the helper channel makes the helper
    /// restore the drive and exit.
    pub fn into_inner(self) -> T {
        self.inner
    }
}

fn not_carried() -> TransportError {
    TransportError::NotSupported("the helper transport carries optical (MMC) drives only")
}

impl<T: Transport> Transport for HelperTransport<T> {
    fn stall_records(&self) -> &[crate::watchdog::StallRecord] {
        self.inner.stall_records()
    }

    fn raw_ata_pio_in(
        &mut self,
        _proof: Checked,
        _cmd: &AtaCommand,
        _buf: &mut [u8],
    ) -> Result<AtaOutcome, TransportError> {
        Err(not_carried())
    }

    fn raw_nvme_admin(
        &mut self,
        _proof: Checked,
        _cmd: &NvmeAdminCommand,
        _buf: &mut [u8],
    ) -> Result<NvmeOutcome, TransportError> {
        Err(not_carried())
    }

    fn raw_mmc_in(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        buf: &mut [u8],
        exact: bool,
    ) -> Result<MmcOutcome, TransportError> {
        self.inner.raw_mmc_in(proof, cmd, buf, exact)
    }

    fn raw_mmc_out(
        &mut self,
        proof: Checked,
        cmd: &MmcCommand,
        data: &[u8],
    ) -> Result<MmcOutcome, TransportError> {
        let Some((client, device)) = &mut self.helper else {
            return self.inner.raw_mmc_out(proof, cmd, data);
        };
        if proof.entry().effect != Effect::DriveState {
            return Err(TransportError::NotSupported(
                "drivesalvage-helper carries drive-state commands only",
            ));
        }
        let policy = proto::policy_to_wire(Policy::ReadOnlyWithDriveState).unwrap_or(0);
        let req = if cmd.opcode() == mmc::OP_MODE_SELECT10 {
            // The allow-list let through only the current page 01h with byte 3
            // changed; the helper reads the page and builds it again itself.
            let count = data
                .get(mmc::MODE_HEADER10_LEN + 3)
                .copied()
                .ok_or_else(|| TransportError::BadRequest("MODE SELECT (10) too short".into()))?;
            Request::SetRetryCount {
                device: *device,
                policy,
                count,
            }
        } else {
            Request::DriveState {
                device: *device,
                policy,
                cdb: cmd.cdb().to_vec(),
                data: data.to_vec(),
            }
        };
        match client.request(&req)? {
            Response::Done {
                transferred,
                recovered,
            } => Ok(MmcOutcome {
                transferred: transferred as usize,
                recovered,
            }),
            Response::RetryCount { .. } => Ok(MmcOutcome {
                transferred: data.len(),
                recovered: None,
            }),
            Response::Error(e) => Err(e.into_transport()),
            other => Err(TransportError::BadRequest(format!(
                "drivesalvage-helper: unexpected reply {other:?}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests;
