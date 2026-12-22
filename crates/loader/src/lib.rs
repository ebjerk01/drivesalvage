// SPDX-License-Identifier: GPL-3.0-or-later
//! Robot disc loaders (autoloaders): one interface for any robot that takes
//! discs from an input stack, puts them in a drive and takes them out again.
//!
//! - [`Loader`]: the operations (info, home, load, unload, reject, status,
//!   pause, resume, recover, abort) with typed errors ([`Error`]: jam, input
//!   empty, output full, no disc, ...).
//! - [`sim::SimLoader`]: a simulated robot for tests and for trying the
//!   batch flow without hardware, with injectable faults.
//! - [`program::ProgramLoader`]: an external driver program that speaks the
//!   JSON contract in docs/LOADER.md, so anyone can write a driver for their
//!   robot in any language.
//! - [`cycle`] and [`run`]: the load / process / unload-or-reject loop a
//!   batch runs per drive.
//!
//! drivesalvage contains no vendor protocol: there is no public
//! specification of the robots' command protocols to implement from, and no
//! hardware to test with.
//!
//! Provenance: original code. The operation list follows the public
//! research summary of loader interfaces (operations named in the public
//! dBpoweramp Batch Ripper driver documentation and the Primera PTRobot API
//! manual; no code or protocol details from either). The driver contract is
//! our own, specified in docs/LOADER.md.

pub mod program;
pub mod sim;

use serde::{Deserialize, Serialize};

/// Version of the driver program contract.
pub const CONTRACT: u32 = 1;

/// What went wrong.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "message", rename_all = "kebab-case")]
pub enum Error {
    /// The mechanism is stuck; someone has to clear it, then `recover`.
    Jam(String),
    /// No disc left in the input.
    InputEmpty,
    /// The output (accepted) bin is full.
    OutputFull,
    /// The reject bin is full.
    RejectFull,
    /// No disc in that drive (or none was picked up).
    NoDisc(String),
    /// Still doing something else, or paused.
    Busy(String),
    /// No such robot or drive.
    NotFound(String),
    /// The robot or driver cannot do that.
    Unsupported(String),
    /// Stopped by `abort` or by the caller.
    Aborted,
    /// The driver program failed or broke the contract.
    Driver(String),
}

impl Error {
    /// The contract's name for the kind.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Jam(_) => "jam",
            Error::InputEmpty => "input-empty",
            Error::OutputFull => "output-full",
            Error::RejectFull => "reject-full",
            Error::NoDisc(_) => "no-disc",
            Error::Busy(_) => "busy",
            Error::NotFound(_) => "not-found",
            Error::Unsupported(_) => "unsupported",
            Error::Aborted => "aborted",
            Error::Driver(_) => "driver",
        }
    }

    /// From a contract error (`kind`, `message`).
    pub fn from_kind(kind: &str, message: &str) -> Error {
        let m = message.to_owned();
        match kind {
            "jam" => Error::Jam(m),
            "input-empty" => Error::InputEmpty,
            "output-full" => Error::OutputFull,
            "reject-full" => Error::RejectFull,
            "no-disc" => Error::NoDisc(m),
            "busy" => Error::Busy(m),
            "not-found" => Error::NotFound(m),
            "unsupported" => Error::Unsupported(m),
            "aborted" => Error::Aborted,
            _ => Error::Driver(if m.is_empty() { kind.to_owned() } else { m }),
        }
    }

    /// Whether a person has to do something at the robot (an alert).
    pub fn needs_person(&self) -> bool {
        matches!(
            self,
            Error::Jam(_) | Error::InputEmpty | Error::OutputFull | Error::RejectFull
        )
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Jam(m) => write!(f, "the loader is jammed: {m}; clear it, then recover"),
            Error::InputEmpty => f.write_str("the loader's input is empty"),
            Error::OutputFull => f.write_str("the loader's output bin is full"),
            Error::RejectFull => f.write_str("the loader's reject bin is full"),
            Error::NoDisc(m) => write!(f, "no disc: {m}"),
            Error::Busy(m) => write!(f, "the loader is busy: {m}"),
            Error::NotFound(m) => write!(f, "not found: {m}"),
            Error::Unsupported(m) => write!(f, "not supported by this loader: {m}"),
            Error::Aborted => f.write_str("aborted"),
            Error::Driver(m) => write!(f, "loader driver: {m}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// A drive the robot serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drive {
    /// The robot's number for it (0-based).
    pub index: u32,
    /// The operating system's device, when the driver knows it (`/dev/sr1`,
    /// a `/dev/disk/by-path` name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default)]
    pub name: String,
}

/// What a robot is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub name: String,
    #[serde(default)]
    pub model: String,
    pub drives: Vec<Drive>,
    /// Optional operations it supports: `home`, `reject`, `pause`,
    /// `recover`, `abort`.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// The mechanism's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Ready,
    Busy,
    Paused,
    /// Needs a person (see `message`), then `recover`.
    Error,
    Offline,
}

/// A drive's tray, as the robot sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveState {
    pub index: u32,
    /// A disc is in it (`None`: the robot cannot tell).
    #[serde(default)]
    pub disc: Option<bool>,
}

/// Status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub state: State,
    /// Discs waiting in the input (`None`: unknown).
    #[serde(default)]
    pub input: Option<u32>,
    /// Discs in the output and reject bins (`None`: unknown).
    #[serde(default)]
    pub output: Option<u32>,
    #[serde(default)]
    pub reject: Option<u32>,
    #[serde(default)]
    pub drives: Vec<DriveState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// A robot disc loader. Implementations may block for as long as a move
/// takes; they are `Send` so a batch can drive them from a worker thread
/// (share one robot between drive workers through a `Mutex`).
pub trait Loader: Send {
    /// Name, drives and capabilities.
    fn info(&mut self) -> Result<Info>;
    /// Moves the mechanism to its start position.
    fn home(&mut self) -> Result<()>;
    /// Takes a disc from the input and puts it in `drive`.
    fn load(&mut self, drive: u32) -> Result<()>;
    /// Takes the disc out of `drive` into the output (done) bin.
    fn unload(&mut self, drive: u32) -> Result<()>;
    /// Takes the disc out of `drive` into the reject bin (failed,
    /// protected, needs another pass).
    fn reject(&mut self, drive: u32) -> Result<()>;
    fn status(&mut self) -> Result<Status>;
    /// Stops taking new discs after the current move.
    fn pause(&mut self) -> Result<()>;
    fn resume(&mut self) -> Result<()>;
    /// Clears an error state after a person fixed the cause.
    fn recover(&mut self) -> Result<()>;
    /// Stops at once, safely.
    fn abort(&mut self) -> Result<()>;
}

/// What to do with a processed disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Disposition {
    /// Done: to the output bin.
    Accept,
    /// Failed, protected, or needs another pass: to the reject bin (the
    /// output bin when the robot has no reject bin).
    Reject,
}

/// One load / process / unload cycle on `drive`. `process` reads the disc
/// (the archive engine) and says where it goes. A robot without a reject
/// bin gets rejected discs in its output bin; the returned disposition says
/// where it actually went.
pub fn cycle(
    l: &mut dyn Loader,
    drive: u32,
    process: &mut dyn FnMut() -> Disposition,
) -> Result<Disposition> {
    l.load(drive)?;
    let d = process();
    match d {
        Disposition::Accept => l.unload(drive).map(|_| d),
        Disposition::Reject => match l.reject(drive) {
            Err(Error::Unsupported(_)) => l.unload(drive).map(|_| Disposition::Accept),
            r => r.map(|_| d),
        },
    }
}

/// What [`run`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    pub accepted: u32,
    pub rejected: u32,
    /// Why it ended: `input-empty`, `stopped`, `limit`, or an error kind.
    pub ended: String,
    /// The error that ended it, in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// A person has to go to the robot (jam, full bin).
    pub needs_person: bool,
}

/// Cycles on `drive` until the input is empty, `stop` says so, `limit`
/// discs are done or an error ends it.
pub fn run(
    l: &mut dyn Loader,
    drive: u32,
    limit: Option<u32>,
    stop: &dyn Fn() -> bool,
    process: &mut dyn FnMut() -> Disposition,
) -> RunSummary {
    let mut s = RunSummary::default();
    loop {
        if stop() {
            s.ended = "stopped".into();
            return s;
        }
        if limit.is_some_and(|n| s.accepted + s.rejected >= n) {
            s.ended = "limit".into();
            return s;
        }
        match cycle(l, drive, process) {
            Ok(Disposition::Accept) => s.accepted += 1,
            Ok(Disposition::Reject) => s.rejected += 1,
            Err(Error::InputEmpty) => {
                s.ended = "input-empty".into();
                return s;
            }
            Err(e) => {
                s.ended = e.kind().into();
                s.needs_person = e.needs_person();
                s.error = Some(e.to_string());
                return s;
            }
        }
    }
}

/// Opens a loader: `sim`, `sim:DRIVES:DISCS`, or `program:PATH` /
/// `program:PATH#ROBOT` (an external driver, docs/LOADER.md).
pub fn open(spec: &str) -> Result<Box<dyn Loader>> {
    if spec == "sim" {
        return Ok(Box::new(sim::SimLoader::new(1, 5)));
    }
    if let Some(rest) = spec.strip_prefix("sim:") {
        let mut p = rest.split(':');
        let n = |s: Option<&str>, d: u32| -> Result<u32> {
            match s {
                None | Some("") => Ok(d),
                Some(v) => v
                    .parse()
                    .map_err(|_| Error::NotFound(format!("bad simulated loader '{spec}'"))),
            }
        };
        let drives = n(p.next(), 1)?.clamp(1, 16);
        let discs = n(p.next(), 5)?;
        return Ok(Box::new(sim::SimLoader::new(drives, discs)));
    }
    if let Some(rest) = spec.strip_prefix("program:") {
        let (path, robot) = match rest.rsplit_once('#') {
            Some((p, r)) => (p, Some(r.to_owned())),
            None => (rest, None),
        };
        return Ok(Box::new(program::ProgramLoader::new(path, robot)?));
    }
    Err(Error::NotFound(format!(
        "unknown loader '{spec}' (sim, sim:DRIVES:DISCS or program:PATH)"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_until_empty_with_rejects() {
        let mut l = sim::SimLoader::new(1, 4);
        let mut n = 0;
        let s = run(&mut l, 0, None, &|| false, &mut || {
            n += 1;
            if n == 2 {
                Disposition::Reject
            } else {
                Disposition::Accept
            }
        });
        assert_eq!(
            (s.accepted, s.rejected, s.ended.as_str()),
            (3, 1, "input-empty")
        );
        let st = l.status().unwrap();
        assert_eq!(
            (st.input, st.output, st.reject),
            (Some(0), Some(3), Some(1))
        );
        let mut l = sim::SimLoader::new(1, 4);
        let s = run(&mut l, 0, Some(2), &|| false, &mut || Disposition::Accept);
        assert_eq!((s.accepted, s.ended.as_str()), (2, "limit"));
        let s = run(&mut l, 0, None, &|| true, &mut || Disposition::Accept);
        assert_eq!(s.ended, "stopped");
    }

    #[test]
    fn jam_ends_a_run_and_needs_a_person() {
        let mut l = sim::SimLoader::new(1, 9);
        l.faults.jam_on_load = Some(2);
        let s = run(&mut l, 0, None, &|| false, &mut || Disposition::Accept);
        assert_eq!(
            (s.accepted, s.ended.as_str(), s.needs_person),
            (1, "jam", true)
        );
        assert_eq!(l.status().unwrap().state, State::Error);
        assert!(matches!(l.load(0), Err(Error::Busy(_))));
        l.recover().unwrap();
        assert_eq!(l.status().unwrap().state, State::Ready);
        // A robot without a reject bin puts rejects in the output.
        let mut l = sim::SimLoader::new(1, 1);
        l.reject_bin = false;
        assert_eq!(
            cycle(&mut l, 0, &mut || Disposition::Reject).unwrap(),
            Disposition::Accept
        );
    }

    #[test]
    fn open_specs_and_errors() {
        assert_eq!(open("sim").unwrap().info().unwrap().drives.len(), 1);
        assert_eq!(open("sim:3:10").unwrap().info().unwrap().drives.len(), 3);
        assert!(open("sim:x").is_err());
        assert!(open("vendor:x").is_err());
        assert!(open("program:/no/such/driver").is_err());
        for e in [
            Error::Jam("arm".into()),
            Error::InputEmpty,
            Error::OutputFull,
            Error::NoDisc("".into()),
            Error::Unsupported("reject".into()),
            Error::Aborted,
        ] {
            let back = Error::from_kind(
                e.kind(),
                match &e {
                    Error::Jam(m) | Error::NoDisc(m) | Error::Unsupported(m) => m,
                    _ => "",
                },
            );
            assert_eq!(back, e);
        }
        assert_eq!(Error::from_kind("weird", ""), Error::Driver("weird".into()));
    }
}
