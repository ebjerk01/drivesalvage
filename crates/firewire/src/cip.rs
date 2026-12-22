// SPDX-License-Identifier: GPL-3.0-or-later
//! Common Isochronous Packet (CIP) headers, IEC 61883-1.
//!
//! Quadlet 0: EOH (2 bits, 00b), SID (6), DBS (8, data block size in
//! quadlets), FN (2, fraction number), QPC (3), SPH (1, source packet header
//! present), reserved (2), DBC (8, data block counter).
//! Quadlet 1: EOH (2 bits, 10b), FMT (6), FDF (8), SYT (16). For FMT 20h
//! (MPEG2-TS, IEC 61883-4) FDF and SYT together are a 24-bit FDF whose top bit
//! is TSF.
//!
//! SD-DVCR (IEC 61883-2): FMT 00h, DBS 78h (480 bytes, six DIF blocks per
//! data block), FN 0, FDF bit 7 = 50/60 (1: 625/50), bits 6-2 STYPE (00000b
//! SD). MPEG2-TS (IEC 61883-4): FMT 20h, DBS 6, FN 3 (8 data blocks per source
//! packet), SPH 1; a source packet is a 4-byte source packet header and a
//! 188-byte transport stream packet.
//!
//! Provenance: IEC 61883-1 (CIP header), IEC 61883-2 (SD-DVCR) and IEC 61883-4
//! (MPEG2-TS), as cited above. Original code.

/// DVCR stream (IEC 61883-2).
pub const FMT_DVCR: u8 = 0x00;
/// MPEG2 transport stream (IEC 61883-4).
pub const FMT_MPEG2_TS: u8 = 0x20;
/// SD-DVCR data block size in quadlets.
pub const DBS_SD_DVCR: u8 = 0x78;
/// IEC 61883-4 data block size in quadlets.
pub const DBS_MPEG2_TS: u8 = 6;
/// SYT value meaning "no time stamp in this packet".
pub const SYT_NONE: u16 = 0xFFFF;

/// A parsed CIP header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cip {
    pub sid: u8,
    pub dbs: u8,
    pub fn_: u8,
    pub qpc: u8,
    pub sph: bool,
    pub dbc: u8,
    pub fmt: u8,
    pub fdf: u8,
    pub syt: u16,
}

/// Why a packet is not a usable CIP packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CipError {
    Short(usize),
    BadEoh,
    /// The data does not divide into whole data blocks.
    Ragged {
        len: usize,
        dbs: u8,
    },
}

impl std::fmt::Display for CipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CipError::Short(n) => write!(f, "packet of {n} bytes has no CIP header"),
            CipError::BadEoh => write!(f, "not a two-quadlet CIP header"),
            CipError::Ragged { len, dbs } => {
                write!(f, "{len} data bytes are not whole blocks of {dbs} quadlets")
            }
        }
    }
}

impl Cip {
    /// 50 Hz system flag of a DVCR stream.
    pub fn dv_50(&self) -> bool {
        self.fdf & 0x80 != 0
    }
    /// STYPE of a DVCR stream.
    pub fn dv_stype(&self) -> u8 {
        self.fdf >> 2 & 0x1F
    }
    /// Bytes per data block (DBS 0 means 256 quadlets).
    pub fn block_bytes(&self) -> usize {
        if self.dbs == 0 {
            1024
        } else {
            self.dbs as usize * 4
        }
    }

    pub fn encode(&self) -> [u8; 8] {
        let q0 = u32::from(self.sid & 0x3F) << 24
            | u32::from(self.dbs) << 16
            | u32::from(self.fn_ & 3) << 14
            | u32::from(self.qpc & 7) << 11
            | u32::from(self.sph) << 10
            | u32::from(self.dbc);
        let q1 = 0x8000_0000
            | u32::from(self.fmt & 0x3F) << 24
            | u32::from(self.fdf) << 16
            | u32::from(self.syt);
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&q0.to_be_bytes());
        b[4..].copy_from_slice(&q1.to_be_bytes());
        b
    }
}

/// Split a packet payload into its CIP header and data blocks.
pub fn parse(payload: &[u8]) -> Result<(Cip, &[u8]), CipError> {
    if payload.len() < 8 {
        return Err(CipError::Short(payload.len()));
    }
    let q0 = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let q1 = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    if q0 >> 30 != 0 || q1 >> 30 != 2 {
        return Err(CipError::BadEoh);
    }
    let cip = Cip {
        sid: (q0 >> 24 & 0x3F) as u8,
        dbs: (q0 >> 16) as u8,
        fn_: (q0 >> 14 & 3) as u8,
        qpc: (q0 >> 11 & 7) as u8,
        sph: q0 >> 10 & 1 != 0,
        dbc: q0 as u8,
        fmt: (q1 >> 24 & 0x3F) as u8,
        fdf: (q1 >> 16) as u8,
        syt: q1 as u16,
    };
    let data = &payload[8..];
    if !data.len().is_multiple_of(cip.block_bytes()) {
        return Err(CipError::Ragged {
            len: data.len(),
            dbs: cip.dbs,
        });
    }
    Ok((cip, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_reject() {
        let c = Cip {
            sid: 1,
            dbs: DBS_SD_DVCR,
            fn_: 0,
            qpc: 0,
            sph: false,
            dbc: 0x42,
            fmt: FMT_DVCR,
            fdf: 0x80,
            syt: 0x1234,
        };
        let mut p = c.encode().to_vec();
        p.extend_from_slice(&[0u8; 480]);
        let (d, data) = parse(&p).unwrap();
        assert_eq!(d, c);
        assert!(d.dv_50());
        assert_eq!(data.len(), 480);
        assert_eq!(parse(&p[..7]), Err(CipError::Short(7)));
        assert!(matches!(parse(&p[..100]), Err(CipError::Ragged { .. })));
        let mut bad = p.clone();
        bad[4] = 0;
        assert_eq!(parse(&bad), Err(CipError::BadEoh));
    }
}
