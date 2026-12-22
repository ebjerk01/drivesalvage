// SPDX-License-Identifier: GPL-3.0-or-later
//! The control socket: a Unix stream socket in `$XDG_RUNTIME_DIR`, mode
//! 0600 inside a 0700 folder, so only its owner can connect. One request
//! per line, one response per line; a connection may send many. `subscribe`
//! turns the connection into an event stream (one JSON line per event, and
//! a `ping` line every 15 s). Limits: [`MAX_REQUEST`] bytes per line, 60 s
//! without a request, a fixed number of connections.
//!
//! Provenance: original code; unix(7) sockets.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::api::{self, code, ApiError, Request, API_VERSION, MAX_REQUEST};
use super::daemon::Service;

/// Connections at once (subscribers included).
pub const MAX_CLIENTS: usize = 16;
/// A connection without a request for this long is closed.
const IDLE: Duration = Duration::from_secs(60);
/// A ping on an event stream this often.
const PING: Duration = Duration::from_secs(15);

/// Binds the control socket, refusing when another service answers on it.
pub fn bind(path: &Path) -> Result<UnixListener, String> {
    if let Some(dir) = path.parent() {
        drivesalvage_vhba::paths::private_dir(dir)?;
    }
    if UnixStream::connect(path).is_ok() {
        return Err(format!(
            "the drivesalvage service is already running (on {})",
            path.display()
        ));
    }
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path).map_err(|e| format!("cannot bind {}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot restrict {}: {e}", path.display()))?;
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok(l)
}

/// Why a line could not be read.
enum LineError {
    TooLong,
    Io,
}

/// Reads one line of at most `max` bytes (without the newline); `None` at
/// the end of the stream.
fn read_line(r: &mut impl BufRead, max: usize) -> Result<Option<Vec<u8>>, LineError> {
    let mut line = Vec::new();
    loop {
        let buf = r.fill_buf().map_err(|_| LineError::Io)?;
        if buf.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        match buf.iter().position(|b| *b == b'\n') {
            Some(i) => {
                if line.len() + i > max {
                    return Err(LineError::TooLong);
                }
                line.extend_from_slice(&buf[..i]);
                r.consume(i + 1);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(Some(line));
            }
            None => {
                let n = buf.len();
                if line.len() + n > max {
                    return Err(LineError::TooLong);
                }
                line.extend_from_slice(buf);
                r.consume(n);
            }
        }
    }
}

fn send(w: &mut UnixStream, v: &Value) -> bool {
    let mut s = v.to_string();
    s.push('\n');
    w.write_all(s.as_bytes()).and_then(|()| w.flush()).is_ok()
}

/// Serves one connection until it closes.
fn connection(svc: &Service, mut s: UnixStream) {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(IDLE));
    let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(rs) = s.try_clone() else { return };
    let mut r = BufReader::new(rs);
    loop {
        let line = match read_line(&mut r, MAX_REQUEST) {
            Ok(Some(l)) => l,
            Ok(None) | Err(LineError::Io) => return,
            Err(LineError::TooLong) => {
                let e = ApiError::new(
                    code::TOO_LARGE,
                    format!("a request may be at most {MAX_REQUEST} bytes"),
                );
                send(&mut s, &api::err(&Value::Null, &e));
                return;
            }
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let p = api::parse(&line);
        let resp = match p.request {
            Ok(Request::Subscribe) => {
                let rx = svc.subscribe();
                if !send(
                    &mut s,
                    &api::ok(
                        &p.id,
                        json!({"subscribed": true, "api_version": API_VERSION}),
                    ),
                ) {
                    return;
                }
                let mut last = Instant::now();
                while !svc.is_shut_down() {
                    match rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(line) => {
                            let mut b = line.as_bytes().to_vec();
                            b.push(b'\n');
                            if s.write_all(&b).is_err() {
                                return;
                            }
                            last = Instant::now();
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if last.elapsed() >= PING {
                                if !send(&mut s, &json!({"type": "ping"})) {
                                    return;
                                }
                                last = Instant::now();
                            }
                        }
                        // Dropped for falling behind: the client reconnects.
                        Err(RecvTimeoutError::Disconnected) => {
                            send(&mut s, &json!({"type": "dropped", "reason": "too slow"}));
                            return;
                        }
                    }
                }
                return;
            }
            Ok(req) => match svc.handle(req) {
                Ok(v) => api::ok(&p.id, v),
                Err(e) => api::err(&p.id, &e),
            },
            Err(e) => api::err(&p.id, &e),
        };
        if !send(&mut s, &resp) {
            return;
        }
    }
}

/// Accepts connections until `stop` is set or the service shuts down; each
/// connection runs on a thread of its own, at most `max_clients` at once.
pub fn serve(svc: &Service, l: &UnixListener, stop: &AtomicBool, max_clients: usize) {
    let active = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::SeqCst) && !svc.is_shut_down() {
        match l.accept() {
            Ok((mut s, _)) => {
                if active.load(Ordering::SeqCst) >= max_clients {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                    let e = ApiError::new(
                        code::TOO_MANY_CLIENTS,
                        format!("{max_clients} connections are open already"),
                    );
                    send(&mut s, &api::err(&Value::Null, &e));
                    continue;
                }
                active.fetch_add(1, Ordering::SeqCst);
                let (svc2, a2) = (svc.clone(), active.clone());
                let spawned = std::thread::Builder::new()
                    .name("service-client".into())
                    .spawn(move || {
                        connection(&svc2, s);
                        a2.fetch_sub(1, Ordering::SeqCst);
                    });
                if spawned.is_err() {
                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}
