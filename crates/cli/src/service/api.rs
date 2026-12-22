// SPDX-License-Identifier: GPL-3.0-or-later
//! The background service's control API (docs/API.md): versioned JSON
//! requests and responses, one per line, over a Unix socket that only its
//! owner can open. Everything here is checked before it is used: request
//! size, JSON shape, field types, ids and paths. Every action is a plain
//! request, and every state-changing one is idempotent where it can be, so
//! an HTTP layer can map `POST /api/v1/<cmd>` with the same JSON body onto
//! it one to one.
//!
//! Provenance: original code.

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use drivesalvage_archive::preset::Preset;

/// The API's version. Raised only when a command or field changes meaning
/// or goes away; new commands and new fields keep it.
pub const API_VERSION: u32 = 1;
/// The longest request line accepted (bytes, without the newline).
pub const MAX_REQUEST: usize = 64 * 1024;
/// The most results a list returns.
pub const MAX_LIST: usize = 500;

/// Every command, for `hello`.
pub const COMMANDS: &[&str] = &[
    "hello",
    "status",
    "start",
    "stop",
    "stop_drive",
    "eject",
    "pause",
    "resume",
    "batches",
    "batch",
    "search",
    "limits",
    "subscribe",
];

/// Error codes of a failed request.
pub mod code {
    /// The line is not JSON, or not a JSON object.
    pub const BAD_JSON: &str = "bad-json";
    /// A field is missing, has the wrong type or a bad value.
    pub const BAD_REQUEST: &str = "bad-request";
    /// The request is longer than `MAX_REQUEST`.
    pub const TOO_LARGE: &str = "too-large";
    pub const UNKNOWN_COMMAND: &str = "unknown-command";
    /// The client asked for a newer API version.
    pub const UNSUPPORTED_VERSION: &str = "unsupported-version";
    /// No such drive, job, batch or disc.
    pub const NOT_FOUND: &str = "not-found";
    /// Not now: the drive is reading, the queue is full.
    pub const BUSY: &str = "busy";
    /// The service is not set up (no library).
    pub const NOT_READY: &str = "not-ready";
    /// It was tried and failed (the message says why).
    pub const FAILED: &str = "failed";
    pub const TOO_MANY_CLIENTS: &str = "too-many-clients";
}

/// A request's error: a code and a message for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn new(code: &'static str, message: impl Into<String>) -> ApiError {
        ApiError {
            code,
            message: message.into(),
        }
    }

    pub fn bad(message: impl Into<String>) -> ApiError {
        ApiError::new(code::BAD_REQUEST, message)
    }
}

/// `start`: queue a batch.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct StartArgs {
    /// The caller's id for the job: asking again with the same id gives the
    /// same job instead of a second one.
    pub job: Option<String>,
    /// Some of the service's drives (default: all of them).
    pub drives: Vec<PathBuf>,
    /// A preset of the library (default: the service's).
    pub preset: Option<String>,
    pub name: Option<String>,
    /// Only discs on the "needs another pass" list (`archive retry`), or
    /// only `disc`.
    pub retry: bool,
    pub disc: Option<String>,
    /// Settings for this batch (a partial preset).
    pub limits: Option<Preset>,
}

/// A parsed request.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Hello,
    Status,
    Start(StartArgs),
    /// Stops the running batch (only if it is `job`, when given); with
    /// `clear_queue` the queued jobs are dropped too. A queued `job` is
    /// cancelled.
    Stop {
        job: Option<String>,
        clear_queue: bool,
    },
    StopDrive {
        drive: PathBuf,
    },
    Eject {
        drive: PathBuf,
    },
    Pause,
    Resume,
    Batches {
        limit: usize,
    },
    Batch {
        id: String,
    },
    Search {
        words: Vec<String>,
        kind: Option<String>,
        limit: usize,
    },
    /// Limits for the next disc on (and later batches); `None` with
    /// `clear: false` only reads them.
    Limits {
        set: Option<Preset>,
        clear: bool,
    },
    Subscribe,
}

/// A request line: its `id` (echoed in the response) and the request.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub id: Value,
    pub request: Result<Request, ApiError>,
}

/// Ids of jobs and batches: letters, digits, `-`, `_`, `.`, at most 64.
pub fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn field<T: serde::de::DeserializeOwned + Default>(
    o: &Map<String, Value>,
    key: &str,
) -> Result<T, ApiError> {
    match o.get(key) {
        None | Some(Value::Null) => Ok(T::default()),
        Some(v) => {
            serde_json::from_value(v.clone()).map_err(|e| ApiError::bad(format!("{key}: {e}")))
        }
    }
}

fn drive_field(o: &Map<String, Value>) -> Result<PathBuf, ApiError> {
    let d: String = field(o, "drive")?;
    if d.is_empty() {
        return Err(ApiError::bad(
            "drive: give the drive (its path, e.g. /dev/sr1)",
        ));
    }
    if !d.starts_with('/') || d.len() > 4096 || d.contains('\0') {
        return Err(ApiError::bad("drive: a device path such as /dev/sr1"));
    }
    Ok(PathBuf::from(d))
}

fn limit_field(o: &Map<String, Value>, default: usize) -> Result<usize, ApiError> {
    let n: Option<u64> = field(o, "limit")?;
    Ok(n.map_or(default, |n| (n as usize).clamp(1, MAX_LIST)))
}

/// Parses one request line (without its newline).
pub fn parse(line: &[u8]) -> Parsed {
    let fail = |id: Value, e: ApiError| Parsed {
        id,
        request: Err(e),
    };
    if line.len() > MAX_REQUEST {
        return fail(
            Value::Null,
            ApiError::new(
                code::TOO_LARGE,
                format!("a request may be at most {MAX_REQUEST} bytes"),
            ),
        );
    }
    let v: Value = match serde_json::from_slice(line) {
        Ok(v) => v,
        Err(e) => return fail(Value::Null, ApiError::new(code::BAD_JSON, e.to_string())),
    };
    let Value::Object(o) = v else {
        return fail(
            Value::Null,
            ApiError::new(code::BAD_JSON, "a request is a JSON object"),
        );
    };
    // The id is echoed: a short string or a number only.
    let id = match o.get("id") {
        None => Value::Null,
        Some(v @ Value::Number(_)) => v.clone(),
        Some(Value::String(s)) if s.len() <= 128 => Value::String(s.clone()),
        Some(_) => {
            return fail(
                Value::Null,
                ApiError::bad("id: a number or a string of at most 128 bytes"),
            )
        }
    };
    Parsed {
        request: request(&o),
        id,
    }
}

fn request(o: &Map<String, Value>) -> Result<Request, ApiError> {
    match o.get("api_version") {
        None | Some(Value::Null) => {}
        Some(v) => match v.as_u64() {
            Some(n) if n <= u64::from(API_VERSION) && n > 0 => {}
            Some(n) => {
                return Err(ApiError::new(
                    code::UNSUPPORTED_VERSION,
                    format!("this service speaks API version {API_VERSION}, not {n}"),
                ))
            }
            None => return Err(ApiError::bad("api_version: a whole number")),
        },
    }
    let cmd = match o.get("cmd") {
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(ApiError::bad("cmd: a string")),
        None => return Err(ApiError::bad("cmd: missing (the command, e.g. \"status\")")),
    };
    Ok(match cmd {
        "hello" => Request::Hello,
        "status" => Request::Status,
        "start" => {
            let a: StartArgs = serde_json::from_value(Value::Object(o.clone()))
                .map_err(|e| ApiError::bad(e.to_string()))?;
            if let Some(j) = &a.job {
                if !valid_id(j) {
                    return Err(ApiError::bad(
                        "job: letters, digits, '-', '_' and '.', at most 64",
                    ));
                }
            }
            if a.drives.len() > 64
                || a.drives
                    .iter()
                    .any(|d| !d.is_absolute() || d.as_os_str().len() > 4096)
            {
                return Err(ApiError::bad("drives: device paths such as /dev/sr1"));
            }
            if a.name.as_ref().is_some_and(|n| n.len() > 200) {
                return Err(ApiError::bad("name: at most 200 bytes"));
            }
            if a.disc.as_ref().is_some_and(|d| !valid_id(d)) {
                return Err(ApiError::bad("disc: a disc id"));
            }
            Request::Start(a)
        }
        "stop" => {
            let job: Option<String> = field(o, "job")?;
            if job.as_ref().is_some_and(|j| !valid_id(j)) {
                return Err(ApiError::bad("job: a job id"));
            }
            Request::Stop {
                job,
                clear_queue: field(o, "clear_queue")?,
            }
        }
        "stop_drive" => Request::StopDrive {
            drive: drive_field(o)?,
        },
        "eject" => Request::Eject {
            drive: drive_field(o)?,
        },
        "pause" => Request::Pause,
        "resume" => Request::Resume,
        "batches" => Request::Batches {
            limit: limit_field(o, 50)?,
        },
        "batch" => {
            let id: String = field(o, "batch")?;
            if !valid_id(&id) {
                return Err(ApiError::bad("batch: a batch id (from \"batches\")"));
            }
            Request::Batch { id }
        }
        "search" => {
            let words: Vec<String> = match o.get("words") {
                Some(Value::String(s)) => s.split_whitespace().map(str::to_owned).collect(),
                _ => field(o, "words")?,
            };
            if words.len() > 32 || words.iter().any(|w| w.len() > 200) {
                return Err(ApiError::bad("words: at most 32 words of 200 bytes"));
            }
            let kind: Option<String> = field(o, "type")?;
            if let Some(k) = &kind {
                if drivesalvage_archive::model::Kind::parse(k).is_none() {
                    return Err(ApiError::bad(
                        "type: photo, video, audio, document or other",
                    ));
                }
            }
            if words.is_empty() && kind.is_none() {
                return Err(ApiError::bad("search: give words, or a type"));
            }
            Request::Search {
                words,
                kind,
                limit: limit_field(o, 100)?,
            }
        }
        "limits" => {
            let mut set: Option<Preset> = field(o, "limits")?;
            if let Some(p) = &mut set {
                p.name = "limits".into();
                p.description = None;
                if p.read_options.is_some() {
                    return Err(ApiError::bad(
                        "limits: read options are set with a preset, not here",
                    ));
                }
            }
            Request::Limits {
                set,
                clear: field(o, "clear")?,
            }
        }
        "subscribe" => Request::Subscribe,
        other => {
            let shown: String = other.chars().take(40).collect();
            return Err(ApiError::new(
                code::UNKNOWN_COMMAND,
                format!(
                    "unknown command '{shown}' (commands: {})",
                    COMMANDS.join(", ")
                ),
            ));
        }
    })
}

/// A successful response.
pub fn ok(id: &Value, result: Value) -> Value {
    json!({"api_version": API_VERSION, "id": id, "ok": true, "result": result})
}

/// A failed response.
pub fn err(id: &Value, e: &ApiError) -> Value {
    json!({"api_version": API_VERSION, "id": id, "ok": false,
           "error": {"code": e.code, "message": e.message}})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(s: &str) -> Result<Request, ApiError> {
        parse(s.as_bytes()).request
    }

    fn code_of(s: &str) -> &'static str {
        req(s).unwrap_err().code
    }

    #[test]
    fn requests() {
        assert_eq!(req(r#"{"cmd":"status"}"#).unwrap(), Request::Status);
        let p = parse(br#"{"cmd":"hello","id":7,"api_version":1}"#);
        assert_eq!(p.id, json!(7));
        assert_eq!(p.request.unwrap(), Request::Hello);
        let Request::Start(a) = req(
            r#"{"cmd":"start","job":"web-1","drives":["/dev/sr1"],"limits":{"passes":2},"x":1}"#,
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(a.job.as_deref(), Some("web-1"));
        assert_eq!(a.limits.unwrap().passes, Some(2));
        assert_eq!(
            req(r#"{"cmd":"search","words":"holiday 2004","type":"photo"}"#).unwrap(),
            Request::Search {
                words: vec!["holiday".into(), "2004".into()],
                kind: Some("photo".into()),
                limit: 100
            }
        );
        assert_eq!(
            req(r#"{"cmd":"batches","limit":100000}"#).unwrap(),
            Request::Batches { limit: MAX_LIST }
        );
        assert_eq!(
            req(r#"{"cmd":"stop_drive","drive":"/dev/sr2"}"#).unwrap(),
            Request::StopDrive {
                drive: "/dev/sr2".into()
            }
        );
        let Request::Limits { set, clear } =
            req(r#"{"cmd":"limits","limits":{"minutes":5,"name":"x"}}"#).unwrap()
        else {
            panic!()
        };
        assert_eq!(set.unwrap().minutes, Some(5.0));
        assert!(!clear);
    }

    #[test]
    fn malformed_and_hostile_requests() {
        assert_eq!(code_of(""), code::BAD_JSON);
        assert_eq!(code_of("{"), code::BAD_JSON);
        assert_eq!(code_of("[1,2]"), code::BAD_JSON);
        assert_eq!(code_of("\"status\""), code::BAD_JSON);
        assert_eq!(code_of(r#"{"cmd":5}"#), code::BAD_REQUEST);
        assert_eq!(code_of(r#"{}"#), code::BAD_REQUEST);
        assert_eq!(code_of(r#"{"cmd":"format-c"}"#), code::UNKNOWN_COMMAND);
        assert_eq!(
            code_of(r#"{"cmd":"status","api_version":99}"#),
            code::UNSUPPORTED_VERSION
        );
        assert_eq!(
            code_of(r#"{"cmd":"status","api_version":"1"}"#),
            code::BAD_REQUEST
        );
        assert_eq!(code_of(r#"{"cmd":"eject"}"#), code::BAD_REQUEST);
        assert_eq!(
            code_of(r#"{"cmd":"eject","drive":"sr0"}"#),
            code::BAD_REQUEST
        );
        assert_eq!(code_of(r#"{"cmd":"eject","drive":[1]}"#), code::BAD_REQUEST);
        assert_eq!(
            code_of(r#"{"cmd":"batch","batch":"../../etc/passwd"}"#),
            code::BAD_REQUEST
        );
        assert_eq!(code_of(r#"{"cmd":"start","job":"a/b"}"#), code::BAD_REQUEST);
        assert_eq!(
            code_of(r#"{"cmd":"start","drives":"/dev/sr1"}"#),
            code::BAD_REQUEST
        );
        assert_eq!(
            code_of(r#"{"cmd":"start","limits":{"passes":-1}}"#),
            code::BAD_REQUEST
        );
        assert_eq!(
            code_of(r#"{"cmd":"limits","limits":{"read_options":["--x"]}}"#),
            code::BAD_REQUEST
        );
        assert_eq!(code_of(r#"{"cmd":"search"}"#), code::BAD_REQUEST);
        assert_eq!(
            code_of(r#"{"cmd":"search","words":"x","type":"exe"}"#),
            code::BAD_REQUEST
        );
        // A huge id is not echoed.
        let long = format!(r#"{{"cmd":"status","id":"{}"}}"#, "x".repeat(1000));
        let p = parse(long.as_bytes());
        assert_eq!(p.id, Value::Null);
        assert!(p.request.is_err());
        // Too long, and nested deeply: refused without a crash.
        let big = vec![b' '; MAX_REQUEST + 1];
        assert_eq!(parse(&big).request.unwrap_err().code, code::TOO_LARGE);
        let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert_eq!(
            parse(deep.as_bytes()).request.unwrap_err().code,
            code::BAD_JSON
        );
        let deep = format!(
            r#"{{"cmd":"start","limits":{}1{}}}"#,
            "[".repeat(5000),
            "]".repeat(5000)
        );
        assert!(parse(deep.as_bytes()).request.is_err());
        // Bit-flipped and truncated lines never panic.
        let good = br#"{"cmd":"start","job":"j1","drives":["/dev/sr1"],"limits":{"passes":2,"minutes":1.5}}"#;
        let mut seed = 0x1234_5678u32;
        for i in 0..4000 {
            let mut b = good.to_vec();
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let at = (seed as usize >> 8) % b.len();
            b[at] ^= 1 << (seed % 8);
            if i % 3 == 0 {
                b.truncate(at);
            }
            let _ = parse(&b);
        }
    }

    #[test]
    fn envelopes() {
        let r = ok(&json!("a"), json!({"x": 1}));
        assert_eq!(r["api_version"], API_VERSION);
        assert_eq!(r["ok"], true);
        assert_eq!(r["id"], "a");
        let e = err(&Value::Null, &ApiError::bad("no"));
        assert_eq!(e["error"]["code"], "bad-request");
        assert_eq!(e["ok"], false);
    }
}
