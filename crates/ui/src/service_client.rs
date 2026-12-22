// SPDX-License-Identifier: GPL-3.0-or-later
//! The app as a client of the opt-in background service (docs/SERVICE.md,
//! docs/API.md): whether it runs, its status, the batch commands the Disc
//! library page sends while it runs, its event stream as batch events, and
//! the switches of the page's "Background" group (the service itself, its
//! MusicBrainz names, the weekly library check). No toolkit code here.
//!
//! Provenance: original code over the CLI library's service client
//! (`drivesalvage::service`).

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::Duration;

use drivesalvage::archive::{BatchEvent, RunArgs};
use serde_json::{json, Value};

use crate::library::{DriveCard, DriveState};
use crate::Result;

/// What the page needs of the service's `status`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub library: Option<PathBuf>,
    /// The drives the service watches.
    pub drives: Vec<PathBuf>,
    pub intake_paused: bool,
    /// The running batch, if any.
    pub batch: Option<Running>,
    /// Jobs waiting.
    pub queued: usize,
    /// What each drive does now, as the page's cards (a page that comes
    /// to a running batch starts from these).
    pub cards: Vec<DriveCard>,
}

/// The service's running batch.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Running {
    pub job: String,
    pub batch: Option<String>,
    pub drives: Vec<PathBuf>,
    pub stopping: bool,
}

fn paths(v: &Value) -> Vec<PathBuf> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| p.as_str().or_else(|| p["path"].as_str()))
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default()
}

/// A drive of `status` as a card.
fn card(d: &Value) -> Option<DriveCard> {
    let path = PathBuf::from(d["path"].as_str()?);
    let text = |k: &str| d[k].as_str().map(str::to_owned);
    let progress = d["progress"].as_array().and_then(|p| {
        Some((
            p.first()?.as_u64()?,
            p.get(1)?.as_u64()?,
            p.get(2)?.as_u64()?,
        ))
    });
    Some(DriveCard {
        path,
        model: text("model"),
        state: match d["state"].as_str().unwrap_or_default() {
            "waiting" => DriveState::Waiting,
            "working" | "stopping" => DriveState::Working,
            "attention" => DriveState::Attention,
            "done" => DriveState::Finished,
            _ => DriveState::Starting,
        },
        disc: text("disc"),
        step: text("step").unwrap_or_default(),
        progress,
        attention: text("attention"),
        discs: d["discs"].as_u64().unwrap_or(0) as u32,
        last: text("last"),
    })
}

/// Reads a `status` result.
pub fn parse_status(v: &Value) -> Status {
    Status {
        library: v["library"].as_str().map(PathBuf::from),
        drives: paths(&v["drives"]),
        intake_paused: v["intake"] == "paused",
        batch: v["batch"].as_object().map(|_| Running {
            job: v["batch"]["job"].as_str().unwrap_or_default().to_owned(),
            batch: v["batch"]["batch"].as_str().map(str::to_owned),
            drives: paths(&v["batch"]["drives"]),
            stopping: v["batch"]["stopping"] == true,
        }),
        queued: v["queue"]
            .as_array()
            .map_or(0, |q| q.iter().filter(|j| j["state"] == "queued").count()),
        cards: v["drives"]
            .as_array()
            .map(|a| a.iter().filter_map(card).collect())
            .unwrap_or_default(),
    }
}

/// One line of the event stream, as the page uses it.
#[derive(Debug, Clone)]
pub enum Item {
    /// A batch event of the running batch (`drive`: its index in the
    /// batch's drives).
    Event {
        job: Option<String>,
        drive: Option<usize>,
        event: BatchEvent,
    },
    /// A queued job started (the batch's `batch_started` follows).
    JobStarted { job: String },
    /// A job ended: `done`, `stopped`, `failed` or `cancelled`; its batch
    /// report's id and how it ended.
    JobEnded {
        job: String,
        state: String,
        batch: Option<String>,
        result: Option<String>,
    },
    /// Intake paused or resumed, limits changed, a drive stopped: read
    /// `status` again.
    Changed,
}

/// Turns one event line into an [`Item`]; `drives` are the running batch's
/// drives (from its `batch_started` line or `status`). `None`: a line the
/// page does not use.
pub fn item(v: &Value, drives: &[PathBuf]) -> Option<Item> {
    let job = v["job"].as_str().map(str::to_owned);
    if v["type"] == "service" {
        let j = &v["job"];
        let id = j["id"].as_str().unwrap_or_default().to_owned();
        return Some(match v["event"].as_str()? {
            "job_started" => Item::JobStarted { job: id },
            "job_ended" => Item::JobEnded {
                job: id,
                state: j["state"].as_str().unwrap_or("done").to_owned(),
                batch: j["batch"].as_str().map(str::to_owned),
                result: j["result"].as_str().map(str::to_owned),
            },
            _ => Item::Changed,
        });
    }
    let event = BatchEvent::from_json(v)?;
    let drive = v["drive"]
        .as_str()
        .and_then(|d| drives.iter().position(|p| p == Path::new(d)));
    Some(Item::Event { job, drive, event })
}

/// The service's job settings from the page's: a partial preset over the
/// service's own (its idle time decides when a batch ends).
pub fn job_limits(a: &RunArgs) -> Value {
    let mut p = a.to_preset("app");
    p.wait_seconds = None;
    serde_json::to_value(p).unwrap_or(Value::Null)
}

/// The `start` request's arguments for a batch the page starts.
pub fn start_args(a: &RunArgs, job: &str) -> Value {
    json!({
        "job": job,
        "drives": a.drives,
        "preset": a.preset,
        "name": a.name,
        "retry": a.retry_only && a.only_disc.is_none(),
        "disc": a.only_disc,
        "limits": job_limits(a),
    })
}

#[cfg(unix)]
mod imp {
    use super::*;
    use drivesalvage::service::{self, client, config, systemd};

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn human(e: client::ClientError) -> String {
        match e {
            client::ClientError::NotRunning(_) => "The background service is not running".into(),
            client::ClientError::Io(m) => format!("The background service did not answer: {m}"),
            client::ClientError::Api { message, .. } => message,
        }
    }

    pub fn running() -> bool {
        service::is_running()
    }

    pub fn call(cmd: &str, args: Value) -> Result<Value> {
        client::call(&config::socket(), cmd, args, TIMEOUT).map_err(human)
    }

    pub struct Stream(client::Subscription);

    impl Stream {
        pub fn next_line(&mut self) -> Option<Value> {
            self.0.next_event()
        }

        pub fn closer(&self) -> Option<std::os::unix::net::UnixStream> {
            self.0.closer().ok()
        }
    }

    pub fn subscribe() -> Result<Stream> {
        client::subscribe(&config::socket(), Duration::from_secs(40))
            .map(Stream)
            .map_err(human)
    }

    pub fn background_on() -> bool {
        systemd::unit_state(config::UNIT).0 == "enabled"
    }

    pub fn set_background(on: bool, library: Option<&Path>, names: bool) -> Result<()> {
        if on {
            let path = config::config_file();
            let mut c = config::ServiceConfig::load(&path)?;
            // The page's library: the service archives into it.
            match library {
                Some(l) => c.library = Some(l.to_owned()),
                None if c.library.is_none() => {
                    return Err(
                        "Choose the library folder first: the service archives into it".into(),
                    )
                }
                None => {}
            }
            c.names = names;
            c.save(&path)?;
            service::enable()
        } else {
            service::disable()
        }
    }

    /// Changes the service's settings, when it has any (it was switched on
    /// once).
    fn change(f: impl FnOnce(&mut config::ServiceConfig)) -> Result<()> {
        let path = config::config_file();
        if !path.exists() {
            return Ok(());
        }
        let mut c = config::ServiceConfig::load(&path)?;
        f(&mut c);
        c.save(&path)
    }

    pub fn set_names(on: bool) -> Result<()> {
        change(|c| c.names = on)
    }

    pub fn set_library(lib: &Path) -> Result<()> {
        change(|c| c.library = Some(lib.to_owned()))
    }

    pub fn library_check_on(lib: &Path) -> bool {
        systemd::library_check_on(lib)
    }

    pub fn set_library_check(lib: &Path, on: bool) -> Result<()> {
        systemd::set_library_check(lib, on)
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;

    const NO: &str = "The background service needs Linux";

    pub fn running() -> bool {
        false
    }

    pub fn call(_: &str, _: Value) -> Result<Value> {
        Err(NO.into())
    }

    pub struct Stream;

    impl Stream {
        pub fn next_line(&mut self) -> Option<Value> {
            None
        }
    }

    pub fn subscribe() -> Result<Stream> {
        Err(NO.into())
    }

    pub fn background_on() -> bool {
        false
    }

    pub fn set_background(_: bool, _: Option<&Path>, _: bool) -> Result<()> {
        Err(NO.into())
    }

    pub fn set_names(_: bool) -> Result<()> {
        Ok(())
    }

    pub fn set_library(_: &Path) -> Result<()> {
        Ok(())
    }

    pub fn library_check_on(_: &Path) -> bool {
        false
    }

    pub fn set_library_check(_: &Path, _: bool) -> Result<()> {
        Err(NO.into())
    }
}

pub use imp::{
    background_on, call, library_check_on, running, set_background, set_library, set_library_check,
    set_names, subscribe, Stream,
};

/// The service's status, or why it cannot be had.
pub fn status() -> Result<Status> {
    call("status", json!({})).map(|v| parse_status(&v))
}

/// Starts a batch in the service (the same `job` id twice gives one job).
pub fn start(a: &RunArgs, job: &str) -> Result<Value> {
    call("start", start_args(a, job))
}

/// Stops the running batch after its current step.
pub fn stop(job: Option<&str>) -> Result<Value> {
    call("stop", json!({ "job": job }))
}

/// Stops one drive of the running batch; the others go on.
pub fn stop_drive(drive: &Path) -> Result<Value> {
    call("stop_drive", json!({ "drive": drive }))
}

/// Opens a drive's tray.
pub fn eject(drive: &Path) -> Result<Value> {
    call("eject", json!({ "drive": drive }))
}

/// Pauses (no new disc is taken in) or resumes intake.
pub fn set_intake(paused: bool) -> Result<Value> {
    call(if paused { "pause" } else { "resume" }, json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_and_stream_lines() {
        let s = parse_status(&json!({
            "library": "/lib",
            "intake": "paused",
            "drives": [{"path": "/dev/sr1", "state": "idle"},
                       {"path": "/dev/sr2", "state": "working", "disc": "FAMILY",
                        "step": "Read disc", "progress": [10, 100, 1], "discs": 2}],
            "batch": {"job": "j-1", "batch": "b1", "drives": ["/dev/sr2"], "stopping": false},
            "queue": [{"state": "running"}, {"state": "queued"}],
        }));
        assert_eq!(s.library.as_deref(), Some(Path::new("/lib")));
        assert!(s.intake_paused);
        assert_eq!(s.drives.len(), 2);
        let b = s.batch.expect("a batch");
        assert_eq!(b.job, "j-1");
        assert_eq!(b.drives, vec![PathBuf::from("/dev/sr2")]);
        assert_eq!(s.queued, 1);
        let c = &s.cards[1];
        assert_eq!(c.state, DriveState::Working);
        assert_eq!(c.disc.as_deref(), Some("FAMILY"));
        assert_eq!(c.progress, Some((10, 100, 1)));
        assert_eq!(c.discs, 2);
        assert_eq!(parse_status(&json!({"batch": null})).batch, None);

        let drives = vec![PathBuf::from("/dev/sr1"), PathBuf::from("/dev/sr2")];
        let it = item(
            &json!({"type": "waiting", "state": "Insert a disc", "drive": "/dev/sr2", "job": "j-1"}),
            &drives,
        );
        assert!(matches!(
            it,
            Some(Item::Event {
                drive: Some(1),
                event: BatchEvent::Waiting { .. },
                ..
            })
        ));
        let it = item(
            &json!({"type": "service", "event": "job_ended",
                    "job": {"id": "j-1", "state": "stopped", "batch": "b1", "result": "stopped"}}),
            &drives,
        );
        match it {
            Some(Item::JobEnded {
                job,
                state,
                batch,
                result,
            }) => {
                assert_eq!(job, "j-1");
                assert_eq!(state, "stopped");
                assert_eq!(batch.as_deref(), Some("b1"));
                assert_eq!(result.as_deref(), Some("stopped"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            item(&json!({"type": "service", "event": "limits"}), &drives),
            Some(Item::Changed)
        ));
        assert!(item(&json!({"type": "nonsense"}), &drives).is_none());
    }

    #[test]
    fn a_page_batch_as_a_start_request() {
        let mut a = RunArgs::new(PathBuf::from("/dev/sr1"), PathBuf::from("/lib"));
        a.drives = vec![PathBuf::from("/dev/sr1")];
        a.max_discs = Some(5);
        a.wait_seconds = Some(30);
        a.name = Some("Box 3".into());
        let v = start_args(&a, "app-1");
        assert_eq!(v["job"], "app-1");
        assert_eq!(v["drives"][0], "/dev/sr1");
        assert_eq!(v["name"], "Box 3");
        assert_eq!(v["retry"], false);
        assert_eq!(v["limits"]["max_discs"], 5);
        assert!(v["limits"]["wait_seconds"].is_null());
    }
}
