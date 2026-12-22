// SPDX-License-Identifier: GPL-3.0-or-later
//! The vhba control-device wire format: the request the kernel hands userspace
//! on `read(2)` of `/dev/vhba_ctl`, and the response userspace `write(2)`s back.
//!
//! Each `open(2)` of `/dev/vhba_ctl` creates one SCSI target on the vhba host;
//! closing the file removes it. A `read` returns one queued command:
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 4 | metatag (identifies the command in the response) |
//! | 4 | 4 | LUN |
//! | 8 | 16 | CDB (padded) |
//! | 24 | 1 | CDB length |
//! | 25 | 3 | padding (C struct alignment) |
//! | 28 | 4 | data length (the command's buffer length) |
//! | 32 | n | data-out bytes, present only for commands that send data |
//!
//! All integers are in host byte order. The response is a 12-byte header
//! (metatag, status, data length) followed by either the data-in bytes (status
//! 0) or the sense data (any other status; the kernel keeps at most 96 bytes).
//! The status is the SCSI result word, whose low byte is the SAM status (02h
//! CHECK CONDITION). A response cannot carry data and sense together, so a
//! command that fails part-way reports only its sense data.
//!
//! Provenance: the layout of `struct vhba_request` / `struct vhba_response` and
//! the read/write semantics are taken from the public vhba kernel module source
//! (`vhba.c`, vhba-module 20250329, GPL-2.0-or-later, by Chia-I Wu; installed by
//! the vhba-dkms package under /usr/src), used only as the interface definition
//! of a dependency. SAM status codes from SAM-5. No CDEmu or libMirage code was
//! read.

use std::fmt;

/// Bytes of the request header (`struct vhba_request`, with alignment padding).
pub const REQUEST_LEN: usize = 32;
/// Bytes of the response header (`struct vhba_response`).
pub const RESPONSE_HEADER_LEN: usize = 12;
/// The CDB field's size.
pub const MAX_CDB: usize = 16;
/// The most sense bytes the kernel keeps (`SCSI_SENSE_BUFFERSIZE`).
pub const MAX_SENSE: usize = 96;
/// SAM status GOOD.
pub const STATUS_GOOD: u32 = 0x00;
/// SAM status CHECK CONDITION.
pub const STATUS_CHECK_CONDITION: u32 = 0x02;
/// The largest transfer the vhba host accepts in one command: 256 scatter
/// segments of at most one 4 KiB page (`sg_tablesize`, `max_segment_size`).
/// The request buffer must hold the header and this much data-out.
pub const MAX_TRANSFER: usize = 256 * 4096;

/// A malformed request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoError {
    /// Fewer bytes than a request header.
    Short(usize),
    /// A CDB length outside 1..=16.
    CdbLength(u8),
    /// Data-out bytes but a different data length in the header.
    DataLength { header: u32, got: usize },
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProtoError::Short(n) => write!(f, "vhba request of {n} bytes (needs {REQUEST_LEN})"),
            ProtoError::CdbLength(n) => write!(f, "vhba request with a CDB of {n} bytes"),
            ProtoError::DataLength { header, got } => {
                write!(f, "vhba request says {header} data bytes but carries {got}")
            }
        }
    }
}

impl std::error::Error for ProtoError {}

/// Which way a command's data moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Data {
    /// No data phase.
    None,
    /// The target returns up to this many bytes.
    In(usize),
    /// The initiator sent these bytes.
    Out(Vec<u8>),
}

/// One SCSI command from the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub metatag: u32,
    pub lun: u32,
    cdb: [u8; MAX_CDB],
    cdb_len: u8,
    pub data: Data,
}

fn ne32(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl Request {
    /// Parses the `n` bytes one `read` returned.
    ///
    /// The direction is not in the header: data-out bytes follow it exactly
    /// when the command sends data, so a request longer than the header is a
    /// data-out command, and one of exactly the header with a nonzero data
    /// length is a data-in command.
    pub fn parse(b: &[u8]) -> Result<Request, ProtoError> {
        if b.len() < REQUEST_LEN {
            return Err(ProtoError::Short(b.len()));
        }
        let cdb_len = b[24];
        if cdb_len == 0 || usize::from(cdb_len) > MAX_CDB {
            return Err(ProtoError::CdbLength(cdb_len));
        }
        let mut cdb = [0u8; MAX_CDB];
        cdb.copy_from_slice(&b[8..24]);
        let data_len = ne32(b, 28);
        let extra = &b[REQUEST_LEN..];
        let data = if !extra.is_empty() {
            if extra.len() as u64 != u64::from(data_len) {
                return Err(ProtoError::DataLength {
                    header: data_len,
                    got: extra.len(),
                });
            }
            Data::Out(extra.to_vec())
        } else if data_len == 0 {
            Data::None
        } else {
            Data::In(data_len as usize)
        };
        Ok(Request {
            metatag: ne32(b, 0),
            lun: ne32(b, 4),
            cdb,
            cdb_len,
            data,
        })
    }

    /// The CDB, `cdb_len` bytes.
    pub fn cdb(&self) -> &[u8] {
        &self.cdb[..usize::from(self.cdb_len)]
    }

    /// Encodes the request as the kernel would (tests and tools).
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0u8; REQUEST_LEN];
        b[0..4].copy_from_slice(&self.metatag.to_ne_bytes());
        b[4..8].copy_from_slice(&self.lun.to_ne_bytes());
        b[8..24].copy_from_slice(&self.cdb);
        b[24] = self.cdb_len;
        let len = match &self.data {
            Data::None => 0,
            Data::In(n) => *n,
            Data::Out(d) => d.len(),
        };
        b[28..32].copy_from_slice(&(len as u32).to_ne_bytes());
        if let Data::Out(d) = &self.data {
            b.extend_from_slice(d);
        }
        b
    }

    /// A request (tests and tools). `cdb` is truncated to 16 bytes.
    pub fn new(metatag: u32, lun: u32, cdb: &[u8], data: Data) -> Request {
        let n = cdb.len().clamp(1, MAX_CDB);
        let mut c = [0u8; MAX_CDB];
        c[..cdb.len().min(MAX_CDB)].copy_from_slice(&cdb[..cdb.len().min(MAX_CDB)]);
        Request {
            metatag,
            lun,
            cdb: c,
            cdb_len: n as u8,
            data,
        }
    }
}

/// How a command ended, as the bridge reports it to the kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// GOOD after placing `transferred` bytes in the data-in buffer.
    Good { transferred: usize },
    /// CHECK CONDITION with this sense data.
    Check { sense: Vec<u8> },
}

/// Encodes the response to `metatag`. `data_in` is the command's data-in
/// buffer; for GOOD its first `transferred` bytes are sent (the kernel sets the
/// residual from the shortfall).
pub fn encode_response(metatag: u32, outcome: &Outcome, data_in: &[u8]) -> Vec<u8> {
    let (status, payload): (u32, &[u8]) = match outcome {
        Outcome::Good { transferred } => {
            (STATUS_GOOD, &data_in[..(*transferred).min(data_in.len())])
        }
        Outcome::Check { sense } => (STATUS_CHECK_CONDITION, &sense[..sense.len().min(MAX_SENSE)]),
    };
    let mut b = Vec::with_capacity(RESPONSE_HEADER_LEN + payload.len());
    b.extend_from_slice(&metatag.to_ne_bytes());
    b.extend_from_slice(&status.to_ne_bytes());
    b.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    b.extend_from_slice(payload);
    b
}

/// A decoded response (tests and tools).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub metatag: u32,
    pub status: u32,
    pub payload: Vec<u8>,
}

/// Decodes a response written by [`encode_response`].
pub fn decode_response(b: &[u8]) -> Option<Response> {
    if b.len() < RESPONSE_HEADER_LEN {
        return None;
    }
    let len = ne32(b, 8) as usize;
    let payload = b.get(RESPONSE_HEADER_LEN..RESPONSE_HEADER_LEN.checked_add(len)?)?;
    Some(Response {
        metatag: ne32(b, 0),
        status: ne32(b, 4),
        payload: payload.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip_and_direction() {
        let r = Request::new(7, 0, &[0x28, 0, 0, 0, 0, 16, 0, 0, 1, 0], Data::In(2048));
        let b = r.encode();
        assert_eq!(b.len(), REQUEST_LEN);
        assert_eq!(b[24], 10);
        let p = Request::parse(&b).unwrap();
        assert_eq!(p, r);
        assert_eq!(p.cdb(), &[0x28, 0, 0, 0, 0, 16, 0, 0, 1, 0]);

        let out = Request::new(
            9,
            0,
            &[0x55, 0x10, 0, 0, 0, 0, 0, 0, 4, 0],
            Data::Out(vec![1, 2, 3, 4]),
        );
        let b = out.encode();
        assert_eq!(b.len(), REQUEST_LEN + 4);
        assert_eq!(
            Request::parse(&b).unwrap().data,
            Data::Out(vec![1, 2, 3, 4])
        );

        let none = Request::new(1, 0, &[0, 0, 0, 0, 0, 0], Data::None);
        assert_eq!(Request::parse(&none.encode()).unwrap().data, Data::None);
    }

    #[test]
    fn malformed_requests_are_refused() {
        assert_eq!(Request::parse(&[0; 31]), Err(ProtoError::Short(31)));
        let mut b = Request::new(1, 0, &[0x12, 0, 0, 0, 36, 0], Data::In(36)).encode();
        b[24] = 0;
        assert_eq!(Request::parse(&b), Err(ProtoError::CdbLength(0)));
        b[24] = 17;
        assert_eq!(Request::parse(&b), Err(ProtoError::CdbLength(17)));
        b[24] = 6;
        b.extend_from_slice(&[0; 3]);
        assert_eq!(
            Request::parse(&b),
            Err(ProtoError::DataLength { header: 36, got: 3 })
        );
    }

    #[test]
    fn parse_survives_random_bytes() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        for len in 0..200 {
            let b: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            if let Ok(r) = Request::parse(&b) {
                assert!(!r.cdb().is_empty() && r.cdb().len() <= MAX_CDB);
            }
        }
    }

    #[test]
    fn responses() {
        let buf = [5u8; 64];
        let b = encode_response(3, &Outcome::Good { transferred: 8 }, &buf);
        let r = decode_response(&b).unwrap();
        assert_eq!((r.metatag, r.status, r.payload.len()), (3, 0, 8));
        // A transfer count beyond the buffer is clamped.
        let b = encode_response(3, &Outcome::Good { transferred: 999 }, &buf);
        assert_eq!(decode_response(&b).unwrap().payload.len(), 64);
        let b = encode_response(
            4,
            &Outcome::Check {
                sense: vec![0x70; 200],
            },
            &buf,
        );
        let r = decode_response(&b).unwrap();
        assert_eq!(
            (r.status, r.payload.len()),
            (STATUS_CHECK_CONDITION, MAX_SENSE)
        );
        assert!(decode_response(&b[..11]).is_none());
        assert!(decode_response(&b[..20]).is_none());
    }
}
