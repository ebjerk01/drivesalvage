// SPDX-License-Identifier: GPL-3.0-or-later
//! The private channel between drivesalvage and `drivesalvage-helper`: framed
//! binary messages over the helper's stdin (requests) and stdout (replies).
//!
//! # Framing
//!
//! A frame is a 2-byte big-endian payload length `n` followed by `n` bytes of
//! payload; `n` must be 1 to [`MAX_REQUEST`] (requests) or [`MAX_RESPONSE`]
//! (replies). End of stream before the first length byte is a clean close;
//! anything shorter than a whole frame is an error. The first payload byte is
//! the message type; the rest is decoded field by field with explicit lengths,
//! and trailing bytes are an error, so every frame has exactly one meaning.
//!
//! # Requests
//!
//! | Type | Message | Fields |
//! |------|---------|--------|
//! | 01h | Hello | version u16 |
//! | 02h | DriveState | device u8, policy u8, CDB (u8 length, 6-16 bytes), data (u8 length, 0-64 bytes) |
//! | 03h | SetRetryCount | device u8, policy u8, count u8 |
//! | 04h | Restore | device u8 |
//!
//! # Replies
//!
//! | Type | Message | Fields |
//! |------|---------|--------|
//! | 81h | Hello | version u16, devices (u8 count, each five u8-length strings) |
//! | 82h | Done | transferred u32, recovered u8 flag + key, ASC, ASCQ |
//! | 83h | RetryCount | previous u8, sent u8, page before (u16 length) |
//! | 84h | Restored | ok u8, report (u16-length string) |
//! | E0h | Error | kind u8, then the kind's fields |
//!
//! Strings are UTF-8. The protocol carries no paths, no file names and no
//! command other than the drive-state ones: what a request may ask for is
//! fixed here, and the helper validates every field again.
//!
//! Provenance: original design for this project.

use std::fmt;
use std::io::{self, Read, Write};

use drivesalvage_core::Policy;

use crate::TransportError;

/// Protocol version; the helper refuses any other.
pub const PROTOCOL_VERSION: u16 = 1;
/// Largest request payload.
pub const MAX_REQUEST: usize = 128;
/// Largest reply payload.
pub const MAX_RESPONSE: usize = 8192;
/// Most devices one helper binds.
pub const MAX_DEVICES: usize = 8;
/// Longest CDB.
pub const MAX_CDB: usize = 16;
/// Longest data-out parameter list in a request (SET STREAMING sends 28).
pub const MAX_DATA: usize = 64;
/// Longest text field in a reply (longer text is cut).
pub const MAX_TEXT: usize = 2048;

/// Policy byte on the wire.
pub const WIRE_READ_ONLY: u8 = 0;
/// Policy byte for [`Policy::ReadOnlyWithDriveState`].
pub const WIRE_DRIVE_STATE: u8 = 1;
/// Policy byte for [`Policy::ReadOnlyWithTapeMotion`] (reserved: no helper
/// command uses it yet).
pub const WIRE_TAPE_MOTION: u8 = 2;

/// The wire byte of a policy, `None` for policies the helper never carries.
pub fn policy_to_wire(p: Policy) -> Option<u8> {
    match p {
        Policy::ReadOnly => Some(WIRE_READ_ONLY),
        Policy::ReadOnlyWithDriveState => Some(WIRE_DRIVE_STATE),
        Policy::ReadOnlyWithTapeMotion => Some(WIRE_TAPE_MOTION),
        _ => None,
    }
}

/// The policy of a wire byte.
pub fn policy_from_wire(b: u8) -> Option<Policy> {
    match b {
        WIRE_READ_ONLY => Some(Policy::ReadOnly),
        WIRE_DRIVE_STATE => Some(Policy::ReadOnlyWithDriveState),
        WIRE_TAPE_MOTION => Some(Policy::ReadOnlyWithTapeMotion),
        _ => None,
    }
}

/// A request from the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Hello {
        version: u16,
    },
    /// SET CD SPEED or SET STREAMING, as built by the client.
    DriveState {
        device: u8,
        policy: u8,
        cdb: Vec<u8>,
        data: Vec<u8>,
    },
    /// Set page 01h's Read Retry Count; the helper reads the page and builds
    /// the MODE SELECT itself.
    SetRetryCount {
        device: u8,
        policy: u8,
        count: u8,
    },
    /// Undo every change made through the helper on `device` now.
    Restore {
        device: u8,
    },
}

/// A device the helper bound.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceInfo {
    /// The SCSI generic node the helper opened (`/dev/sgN`).
    pub node: String,
    pub vendor: String,
    pub product: String,
    /// Unit serial number (VPD page 80h), empty when the drive has none.
    pub serial: String,
    /// The SCSI device's sysfs path.
    pub sysfs: String,
}

/// A reply from the helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    Hello {
        version: u16,
        devices: Vec<DeviceInfo>,
    },
    Done {
        transferred: u32,
        recovered: Option<(u8, u8, u8)>,
    },
    RetryCount {
        previous: u8,
        sent: bool,
        before: Vec<u8>,
    },
    Restored {
        ok: bool,
        report: String,
    },
    Error(WireError),
}

/// An error as the helper reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// Refused before any I/O: policy, allow-list, unknown device.
    Refused(String),
    /// The command's fields or data failed validation; not sent.
    BadRequest(String),
    /// The drive is no longer the one bound; the helper refuses it from now on.
    DeviceChanged(String),
    Sense {
        key: u8,
        asc: u8,
        ascq: u8,
    },
    Io {
        errno: i32,
        message: String,
    },
    Host {
        scsi_status: u8,
        host_status: u16,
        driver_status: u16,
    },
    ShortTransfer {
        expected: u32,
        got: u32,
    },
    Other(String),
}

const E_REFUSED: u8 = 1;
const E_BAD_REQUEST: u8 = 2;
const E_DEVICE_CHANGED: u8 = 3;
const E_SENSE: u8 = 4;
const E_IO: u8 = 5;
const E_HOST: u8 = 6;
const E_SHORT: u8 = 7;
const E_OTHER: u8 = 8;

impl WireError {
    /// The wire form of a transport error.
    pub fn from_transport(e: &TransportError) -> WireError {
        match e {
            TransportError::Refused { .. } | TransportError::NotSupported(_) => {
                WireError::Refused(e.to_string())
            }
            TransportError::BadRequest(s) => WireError::BadRequest(s.clone()),
            TransportError::Io(io) => WireError::Io {
                errno: io.raw_os_error().unwrap_or(0),
                message: io.to_string(),
            },
            TransportError::Host {
                scsi_status,
                host_status,
                driver_status,
            } => WireError::Host {
                scsi_status: *scsi_status,
                host_status: *host_status,
                driver_status: *driver_status,
            },
            TransportError::Sense { key, asc, ascq } => WireError::Sense {
                key: *key,
                asc: *asc,
                ascq: *ascq,
            },
            TransportError::ShortTransfer { expected, got } => WireError::ShortTransfer {
                expected: u32::try_from(*expected).unwrap_or(u32::MAX),
                got: u32::try_from(*got).unwrap_or(u32::MAX),
            },
            // The helper sends its commands without a stall watchdog; a
            // stall is passed on as its message all the same.
            TransportError::Ata(_)
            | TransportError::Nvme { .. }
            | TransportError::Stalled { .. } => WireError::Other(e.to_string()),
        }
    }

    /// The transport error the client reports. Sense data, host status and
    /// errno keep their meaning, so callers can tell a unit attention or a
    /// missing medium apart exactly as with a direct device.
    pub fn into_transport(self) -> TransportError {
        match self {
            WireError::Refused(s) => {
                TransportError::BadRequest(format!("refused by drivesalvage-helper: {s}"))
            }
            WireError::BadRequest(s) => TransportError::BadRequest(s),
            WireError::DeviceChanged(s) => TransportError::BadRequest(format!(
                "drivesalvage-helper: the drive is not the one it was started for ({s}); \
                 nothing was sent"
            )),
            WireError::Sense { key, asc, ascq } => TransportError::Sense { key, asc, ascq },
            WireError::Io { errno, message } => {
                if errno > 0 {
                    TransportError::Io(io::Error::from_raw_os_error(errno))
                } else {
                    TransportError::Io(io::Error::other(message))
                }
            }
            WireError::Host {
                scsi_status,
                host_status,
                driver_status,
            } => TransportError::Host {
                scsi_status,
                host_status,
                driver_status,
            },
            WireError::ShortTransfer { expected, got } => TransportError::ShortTransfer {
                expected: expected as usize,
                got: got as usize,
            },
            WireError::Other(s) => TransportError::BadRequest(format!("drivesalvage-helper: {s}")),
        }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.clone().into_transport())
    }
}

/// A malformed frame or message.
#[derive(Debug)]
pub enum ProtoError {
    /// The stream ended inside a frame.
    Truncated,
    /// A frame length of zero or above the limit.
    BadLength(usize),
    /// An unknown message type.
    UnknownType(u8),
    /// A field is invalid.
    Field(&'static str),
    /// Bytes after the last field.
    Trailing(usize),
    Io(io::Error),
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtoError::Truncated => f.write_str("truncated frame"),
            ProtoError::BadLength(n) => write!(f, "bad frame length {n}"),
            ProtoError::UnknownType(t) => write!(f, "unknown message type {t:02x}h"),
            ProtoError::Field(w) => write!(f, "invalid field: {w}"),
            ProtoError::Trailing(n) => write!(f, "{n} trailing bytes"),
            ProtoError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ProtoError {}

/// Reads one frame of at most `max` payload bytes. `Ok(None)` at a clean end
/// of stream (before the first length byte).
pub fn read_frame<R: Read + ?Sized>(r: &mut R, max: usize) -> Result<Option<Vec<u8>>, ProtoError> {
    let mut len = [0u8; 2];
    let mut got = 0;
    while got < 2 {
        match r.read(&mut len[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(ProtoError::Truncated),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(ProtoError::Io(e)),
        }
    }
    let n = usize::from(u16::from_be_bytes(len));
    if n == 0 || n > max {
        return Err(ProtoError::BadLength(n));
    }
    let mut body = vec![0u8; n];
    r.read_exact(&mut body).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            ProtoError::Truncated
        } else {
            ProtoError::Io(e)
        }
    })?;
    Ok(Some(body))
}

/// Writes one frame and flushes it.
pub fn write_frame<W: Write + ?Sized>(w: &mut W, payload: &[u8]) -> io::Result<()> {
    let n = u16::try_from(payload.len())
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame length"))?;
    let mut f = Vec::with_capacity(payload.len() + 2);
    f.extend_from_slice(&n.to_be_bytes());
    f.extend_from_slice(payload);
    w.write_all(&f)?;
    w.flush()
}

// ------------------------------------------------------------ encoding

struct Enc(Vec<u8>);

impl Enc {
    fn new(t: u8) -> Enc {
        Enc(vec![t])
    }
    fn u8(&mut self, v: u8) -> &mut Enc {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Enc {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Enc {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn i32(&mut self, v: i32) -> &mut Enc {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    /// Up to 255 bytes with a u8 length.
    fn bytes8(&mut self, b: &[u8]) -> &mut Enc {
        let b = &b[..b.len().min(255)];
        self.0.push(b.len() as u8);
        self.0.extend_from_slice(b);
        self
    }
    /// Up to `max` bytes with a u16 length.
    fn bytes16(&mut self, b: &[u8], max: usize) -> &mut Enc {
        let b = &b[..b.len().min(max)];
        self.0.extend_from_slice(&(b.len() as u16).to_be_bytes());
        self.0.extend_from_slice(b);
        self
    }
    fn str8(&mut self, s: &str) -> &mut Enc {
        self.bytes8(cut(s, 255).as_bytes())
    }
    fn str16(&mut self, s: &str) -> &mut Enc {
        self.bytes16(cut(s, MAX_TEXT).as_bytes(), MAX_TEXT)
    }
}

/// `s` cut to at most `max` bytes on a character boundary.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

struct Dec<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize, what: &'static str) -> Result<&'a [u8], ProtoError> {
        let end = self.at.checked_add(n).ok_or(ProtoError::Field(what))?;
        let s = self.b.get(self.at..end).ok_or(ProtoError::Field(what))?;
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self, what: &'static str) -> Result<u8, ProtoError> {
        Ok(self.take(1, what)?[0])
    }
    fn u16(&mut self, what: &'static str) -> Result<u16, ProtoError> {
        let s = self.take(2, what)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }
    fn u32(&mut self, what: &'static str) -> Result<u32, ProtoError> {
        let s = self.take(4, what)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn i32(&mut self, what: &'static str) -> Result<i32, ProtoError> {
        let s = self.take(4, what)?;
        Ok(i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn bool(&mut self, what: &'static str) -> Result<bool, ProtoError> {
        match self.u8(what)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(ProtoError::Field(what)),
        }
    }
    fn bytes8(&mut self, what: &'static str) -> Result<&'a [u8], ProtoError> {
        let n = usize::from(self.u8(what)?);
        self.take(n, what)
    }
    fn bytes16(&mut self, what: &'static str, max: usize) -> Result<&'a [u8], ProtoError> {
        let n = usize::from(self.u16(what)?);
        if n > max {
            return Err(ProtoError::Field(what));
        }
        self.take(n, what)
    }
    fn str8(&mut self, what: &'static str) -> Result<String, ProtoError> {
        let b = self.bytes8(what)?;
        String::from_utf8(b.to_vec()).map_err(|_| ProtoError::Field(what))
    }
    fn str16(&mut self, what: &'static str) -> Result<String, ProtoError> {
        let b = self.bytes16(what, MAX_TEXT)?;
        String::from_utf8(b.to_vec()).map_err(|_| ProtoError::Field(what))
    }
    fn finish(&self) -> Result<(), ProtoError> {
        match self.b.len() - self.at {
            0 => Ok(()),
            n => Err(ProtoError::Trailing(n)),
        }
    }
}

fn dec(b: &[u8]) -> Result<(u8, Dec<'_>), ProtoError> {
    let (&t, _) = b.split_first().ok_or(ProtoError::BadLength(0))?;
    Ok((t, Dec { b, at: 1 }))
}

impl Request {
    /// The payload of this request.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Request::Hello { version } => Enc::new(0x01).u16(*version).0.clone(),
            Request::DriveState {
                device,
                policy,
                cdb,
                data,
            } => Enc::new(0x02)
                .u8(*device)
                .u8(*policy)
                .bytes8(cdb)
                .bytes8(data)
                .0
                .clone(),
            Request::SetRetryCount {
                device,
                policy,
                count,
            } => Enc::new(0x03).u8(*device).u8(*policy).u8(*count).0.clone(),
            Request::Restore { device } => Enc::new(0x04).u8(*device).0.clone(),
        }
    }

    /// Decodes a request payload strictly: known type, every field in range,
    /// no trailing bytes.
    pub fn decode(b: &[u8]) -> Result<Request, ProtoError> {
        if b.len() > MAX_REQUEST {
            return Err(ProtoError::BadLength(b.len()));
        }
        let (t, mut d) = dec(b)?;
        let r = match t {
            0x01 => Request::Hello {
                version: d.u16("version")?,
            },
            0x02 => {
                let device = d.u8("device")?;
                let policy = d.u8("policy")?;
                let cdb = d.bytes8("cdb")?;
                if !matches!(cdb.len(), 6 | 10 | 12 | 16) {
                    return Err(ProtoError::Field("cdb"));
                }
                let data = d.bytes8("data")?;
                if data.len() > MAX_DATA {
                    return Err(ProtoError::Field("data"));
                }
                Request::DriveState {
                    device,
                    policy,
                    cdb: cdb.to_vec(),
                    data: data.to_vec(),
                }
            }
            0x03 => Request::SetRetryCount {
                device: d.u8("device")?,
                policy: d.u8("policy")?,
                count: d.u8("count")?,
            },
            0x04 => Request::Restore {
                device: d.u8("device")?,
            },
            t => return Err(ProtoError::UnknownType(t)),
        };
        d.finish()?;
        Ok(r)
    }
}

impl Response {
    /// The payload of this reply (never above [`MAX_RESPONSE`]: text is cut).
    pub fn encode(&self) -> Vec<u8> {
        let e = match self {
            Response::Hello { version, devices } => {
                let mut e = Enc::new(0x81);
                e.u16(*version);
                let devices = &devices[..devices.len().min(MAX_DEVICES)];
                e.u8(devices.len() as u8);
                for d in devices {
                    e.str8(&d.node)
                        .str8(&d.vendor)
                        .str8(&d.product)
                        .str8(&d.serial)
                        .str8(&d.sysfs);
                }
                e
            }
            Response::Done {
                transferred,
                recovered,
            } => {
                let mut e = Enc::new(0x82);
                e.u32(*transferred);
                match recovered {
                    Some((k, a, q)) => e.u8(1).u8(*k).u8(*a).u8(*q),
                    None => e.u8(0).u8(0).u8(0).u8(0),
                };
                e
            }
            Response::RetryCount {
                previous,
                sent,
                before,
            } => {
                let mut e = Enc::new(0x83);
                e.u8(*previous).u8(u8::from(*sent)).bytes16(before, 512);
                e
            }
            Response::Restored { ok, report } => {
                let mut e = Enc::new(0x84);
                e.u8(u8::from(*ok)).str16(report);
                e
            }
            Response::Error(w) => {
                let mut e = Enc::new(0xe0);
                match w {
                    WireError::Refused(s) => e.u8(E_REFUSED).str16(s),
                    WireError::BadRequest(s) => e.u8(E_BAD_REQUEST).str16(s),
                    WireError::DeviceChanged(s) => e.u8(E_DEVICE_CHANGED).str16(s),
                    WireError::Sense { key, asc, ascq } => {
                        e.u8(E_SENSE).u8(*key).u8(*asc).u8(*ascq)
                    }
                    WireError::Io { errno, message } => e.u8(E_IO).i32(*errno).str16(message),
                    WireError::Host {
                        scsi_status,
                        host_status,
                        driver_status,
                    } => e
                        .u8(E_HOST)
                        .u8(*scsi_status)
                        .u16(*host_status)
                        .u16(*driver_status),
                    WireError::ShortTransfer { expected, got } => {
                        e.u8(E_SHORT).u32(*expected).u32(*got)
                    }
                    WireError::Other(s) => e.u8(E_OTHER).str16(s),
                };
                e
            }
        };
        e.0
    }

    /// Decodes a reply payload strictly.
    pub fn decode(b: &[u8]) -> Result<Response, ProtoError> {
        if b.len() > MAX_RESPONSE {
            return Err(ProtoError::BadLength(b.len()));
        }
        let (t, mut d) = dec(b)?;
        let r = match t {
            0x81 => {
                let version = d.u16("version")?;
                let n = usize::from(d.u8("device count")?);
                if n > MAX_DEVICES {
                    return Err(ProtoError::Field("device count"));
                }
                let mut devices = Vec::with_capacity(n);
                for _ in 0..n {
                    devices.push(DeviceInfo {
                        node: d.str8("node")?,
                        vendor: d.str8("vendor")?,
                        product: d.str8("product")?,
                        serial: d.str8("serial")?,
                        sysfs: d.str8("sysfs")?,
                    });
                }
                Response::Hello { version, devices }
            }
            0x82 => {
                let transferred = d.u32("transferred")?;
                let flag = d.bool("recovered")?;
                let (k, a, q) = (d.u8("key")?, d.u8("asc")?, d.u8("ascq")?);
                if !flag && (k, a, q) != (0, 0, 0) {
                    return Err(ProtoError::Field("recovered"));
                }
                Response::Done {
                    transferred,
                    recovered: flag.then_some((k, a, q)),
                }
            }
            0x83 => Response::RetryCount {
                previous: d.u8("previous")?,
                sent: d.bool("sent")?,
                before: d.bytes16("before", 512)?.to_vec(),
            },
            0x84 => Response::Restored {
                ok: d.bool("ok")?,
                report: d.str16("report")?,
            },
            0xe0 => Response::Error(match d.u8("error kind")? {
                E_REFUSED => WireError::Refused(d.str16("message")?),
                E_BAD_REQUEST => WireError::BadRequest(d.str16("message")?),
                E_DEVICE_CHANGED => WireError::DeviceChanged(d.str16("message")?),
                E_SENSE => WireError::Sense {
                    key: d.u8("key")?,
                    asc: d.u8("asc")?,
                    ascq: d.u8("ascq")?,
                },
                E_IO => WireError::Io {
                    errno: d.i32("errno")?,
                    message: d.str16("message")?,
                },
                E_HOST => WireError::Host {
                    scsi_status: d.u8("scsi status")?,
                    host_status: d.u16("host status")?,
                    driver_status: d.u16("driver status")?,
                },
                E_SHORT => WireError::ShortTransfer {
                    expected: d.u32("expected")?,
                    got: d.u32("got")?,
                },
                E_OTHER => WireError::Other(d.str16("message")?),
                _ => return Err(ProtoError::Field("error kind")),
            }),
            t => return Err(ProtoError::UnknownType(t)),
        };
        d.finish()?;
        Ok(r)
    }
}
