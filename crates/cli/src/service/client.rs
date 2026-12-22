// SPDX-License-Identifier: GPL-3.0-or-later
//! Talking to the background service: one request ([`call`]) or the event
//! stream ([`subscribe`]). Used by the `service` commands and by the
//! desktop app (through `drivesalvage_appcore::service_client`).
//!
//! Provenance: original code; unix(7) sockets.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use super::api::API_VERSION;

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Nobody listens on the socket: the service is not running.
    NotRunning(String),
    /// The exchange failed (the service stopped, a timeout).
    Io(String),
    /// The service answered with an error: its code and message.
    Api { code: String, message: String },
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::NotRunning(s) => write!(f, "the background service is not running ({s})"),
            ClientError::Io(s) => write!(f, "the background service did not answer: {s}"),
            ClientError::Api { message, .. } => f.write_str(message),
        }
    }
}

fn connect(socket: &Path, timeout: Duration) -> Result<UnixStream, ClientError> {
    let s = UnixStream::connect(socket).map_err(|e| ClientError::NotRunning(e.to_string()))?;
    s.set_read_timeout(Some(timeout))
        .and_then(|()| s.set_write_timeout(Some(timeout)))
        .map_err(|e| ClientError::Io(e.to_string()))?;
    Ok(s)
}

fn write_line(s: &mut UnixStream, v: &Value) -> Result<(), ClientError> {
    let mut b = v.to_string();
    b.push('\n');
    s.write_all(b.as_bytes())
        .map_err(|e| ClientError::Io(e.to_string()))
}

fn read_json(r: &mut impl BufRead) -> Result<Value, ClientError> {
    let mut line = String::new();
    match r.read_line(&mut line) {
        Ok(0) => Err(ClientError::Io("the connection closed".into())),
        Ok(_) => serde_json::from_str(&line).map_err(|e| ClientError::Io(e.to_string())),
        Err(e) => Err(ClientError::Io(e.to_string())),
    }
}

/// Sends `cmd` with `args` (an object whose members are added to the
/// request) and returns the response's `result`.
pub fn call(
    socket: &Path,
    cmd: &str,
    args: Value,
    timeout: Duration,
) -> Result<Value, ClientError> {
    let mut req = match args {
        Value::Object(o) => Value::Object(o),
        _ => json!({}),
    };
    req["cmd"] = cmd.into();
    req["api_version"] = API_VERSION.into();
    let resp = call_raw(socket, &req, timeout)?;
    if resp["ok"] == true {
        Ok(resp["result"].clone())
    } else {
        Err(ClientError::Api {
            code: resp["error"]["code"]
                .as_str()
                .unwrap_or("failed")
                .to_owned(),
            message: resp["error"]["message"]
                .as_str()
                .unwrap_or("the service refused")
                .to_owned(),
        })
    }
}

/// Sends one request object as is and returns the whole response.
pub fn call_raw(socket: &Path, req: &Value, timeout: Duration) -> Result<Value, ClientError> {
    let mut s = connect(socket, timeout)?;
    write_line(&mut s, req)?;
    read_json(&mut BufReader::new(s))
}

/// Whether the service answers on `socket`.
pub fn running(socket: &Path) -> bool {
    call(socket, "hello", json!({}), Duration::from_secs(2)).is_ok()
}

/// An open event stream: each item is one event line (pings skipped).
pub struct Subscription {
    r: BufReader<UnixStream>,
}

impl Subscription {
    /// The next event; `None` when the stream ended. Waits at most the
    /// subscription's timeout (pings arrive every 15 s).
    pub fn next_event(&mut self) -> Option<Value> {
        loop {
            let v = read_json(&mut self.r).ok()?;
            if v["type"] != "ping" {
                return Some(v);
            }
        }
    }

    /// A handle that ends the stream from another thread
    /// (`shutdown(Shutdown::Both)` on it wakes a waiting `next_event`).
    pub fn closer(&self) -> std::io::Result<UnixStream> {
        self.r.get_ref().try_clone()
    }
}

impl Iterator for Subscription {
    type Item = Value;

    fn next(&mut self) -> Option<Value> {
        self.next_event()
    }
}

/// Subscribes to the event stream. A read waits at most `timeout` (use
/// more than 15 s: the service pings).
pub fn subscribe(socket: &Path, timeout: Duration) -> Result<Subscription, ClientError> {
    let mut s = connect(socket, timeout)?;
    write_line(
        &mut s,
        &json!({"cmd": "subscribe", "api_version": API_VERSION}),
    )?;
    let mut r = BufReader::new(s);
    let first = read_json(&mut r)?;
    if first["ok"] != true {
        return Err(ClientError::Api {
            code: first["error"]["code"]
                .as_str()
                .unwrap_or("failed")
                .to_owned(),
            message: first["error"]["message"].as_str().unwrap_or("").to_owned(),
        });
    }
    Ok(Subscription { r })
}
