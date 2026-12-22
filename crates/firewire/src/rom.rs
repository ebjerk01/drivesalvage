// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration ROM (IEEE 1394 / ISO/IEC 13213 / IEEE 1212).
//!
//! Layout: bus information block (quadlet 0: info length, CRC length, CRC;
//! quadlet 1: "1394"; quadlet 2: bus options; quadlets 3-4: the 64-bit GUID),
//! then the root directory. A directory is a header quadlet (length in
//! quadlets, CRC) and entries of key (2-bit type, 6-bit ID) and 24-bit value;
//! types: 0 immediate, 1 CSR offset, 2 leaf, 3 directory (offsets in quadlets
//! from the entry). Keys used: 03h vendor ID, 17h model ID, 12h unit
//! specifier ID, 13h unit software version, 11h unit directory, 01h textual
//! descriptor (a leaf: descriptor type and specifier, width/character
//! set/language, then ASCII text), describing the entry before it.
//!
//! AV/C units are units with specifier 00A02Dh (1394 TA) and a software
//! version 01xxxxh (AV/C, 1394 TA AV/C General Specification).
//!
//! Provenance: IEEE 1394-1995 and ISO/IEC 13213 (IEEE 1212) configuration ROM
//! layout; the AV/C unit specifier and software version from the 1394 TA AV/C
//! Digital Interface Command Set General Specification. Original code.

use serde::Serialize;

/// 1394 Trade Association unit specifier ID.
pub const SPEC_1394TA: u32 = 0x00A02D;
/// AV/C unit software version.
pub const SW_AVC: u32 = 0x010001;

/// What the ROM says about a node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RomInfo {
    pub guid: String,
    pub vendor_id: Option<u32>,
    pub vendor_name: Option<String>,
    pub model_id: Option<u32>,
    pub model_name: Option<String>,
    pub units: Vec<UnitDir>,
}

/// One unit directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UnitDir {
    pub specifier_id: Option<u32>,
    pub version: Option<u32>,
    pub model_id: Option<u32>,
    pub model_name: Option<String>,
}

impl UnitDir {
    pub fn is_avc(&self) -> bool {
        self.specifier_id == Some(SPEC_1394TA) && self.version.is_some_and(|v| v >> 16 == 0x01)
    }
}

impl RomInfo {
    pub fn is_avc(&self) -> bool {
        self.units.iter().any(UnitDir::is_avc)
    }
}

fn q(rom: &[u8], i: usize) -> Option<u32> {
    let b = rom.get(i.checked_mul(4)?..i.checked_mul(4)? + 4)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn text_leaf(rom: &[u8], at: usize) -> Option<String> {
    let len = (q(rom, at)? >> 16) as usize;
    if !(2..=64).contains(&len) {
        return None;
    }
    // Descriptor type 0 (textual), specifier 0, minimal ASCII.
    if q(rom, at + 1)? != 0 {
        return None;
    }
    let mut s = Vec::new();
    for i in 3..=len {
        s.extend_from_slice(&q(rom, at + i)?.to_be_bytes());
    }
    let s: String = s
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| {
            if c.is_ascii_graphic() || c == b' ' {
                c as char
            } else {
                '?'
            }
        })
        .collect();
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Entries of the directory at quadlet `at`, with absolute target positions.
fn dir(rom: &[u8], at: usize) -> Vec<(u8, u32, usize)> {
    let Some(h) = q(rom, at) else {
        return Vec::new();
    };
    let len = ((h >> 16) as usize).min(64);
    (1..=len)
        .filter_map(|i| {
            let e = q(rom, at + i)?;
            let key = (e >> 24) as u8;
            let val = e & 0xFF_FFFF;
            Some((key, val, at + i + val as usize))
        })
        .collect()
}

/// Parse a configuration ROM (big-endian bytes). Missing or malformed parts
/// are left out; this never fails.
pub fn parse(rom: &[u8]) -> RomInfo {
    let mut info = RomInfo::default();
    let Some(q0) = q(rom, 0) else {
        return info;
    };
    let info_len = (q0 >> 24) as usize;
    if let (Some(hi), Some(lo)) = (q(rom, 3), q(rom, 4)) {
        info.guid = format!("{hi:08x}{lo:08x}");
    }
    if info_len < 4 {
        return info;
    }
    let root = dir(rom, 1 + info_len);
    let mut last = 0u8;
    for &(key, val, target) in &root {
        match key {
            0x03 => info.vendor_id = Some(val),
            0x17 => info.model_id = Some(val),
            0x81 => {
                let t = text_leaf(rom, target);
                match last {
                    0x03 if info.vendor_name.is_none() => info.vendor_name = t,
                    0x17 if info.model_name.is_none() => info.model_name = t,
                    _ => {}
                }
            }
            0xD1 => {
                let mut u = UnitDir::default();
                let mut ulast = 0u8;
                for &(k, v, t) in &dir(rom, target) {
                    match k {
                        0x12 => u.specifier_id = Some(v),
                        0x13 => u.version = Some(v),
                        0x17 => u.model_id = Some(v),
                        0x81 if ulast == 0x17 => u.model_name = text_leaf(rom, t),
                        _ => {}
                    }
                    ulast = k;
                }
                if info.units.len() < 8 {
                    info.units.push(u);
                }
            }
            _ => {}
        }
        last = key;
    }
    if info.model_name.is_none() {
        info.model_name = info.units.iter().find_map(|u| u.model_name.clone());
    }
    info
}

/// Build a ROM for a simulated AV/C node (CRCs are left zero).
pub fn build(guid: u64, vendor_id: u32, vendor: &str, model_id: u32, model: &str) -> Vec<u8> {
    let leaf = |s: &str| -> Vec<u32> {
        let mut bytes = s.as_bytes().to_vec();
        while !bytes.len().is_multiple_of(4) || bytes.is_empty() {
            bytes.push(0);
        }
        let mut v = vec![((bytes.len() / 4 + 2) as u32) << 16, 0, 0];
        v.extend(
            bytes
                .chunks(4)
                .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]])),
        );
        v
    };
    let vl = leaf(vendor);
    let ml = leaf(model);
    // Root directory: vendor ID, vendor text, model ID, model text, unit dir.
    let root_len = 5usize;
    let root_at = 5usize;
    let vl_at = root_at + 1 + root_len;
    let ml_at = vl_at + vl.len();
    let unit_at = ml_at + ml.len();
    let mut r = vec![
        4 << 24 | 4 << 16,
        0x3133_3934,
        0xE000_A002,
        (guid >> 32) as u32,
        guid as u32,
        (root_len as u32) << 16,
    ];
    let entry = |key: u32, at: usize, target: usize| key << 24 | (target - at) as u32;
    r.push(0x03 << 24 | vendor_id);
    r.push(entry(0x81, root_at + 2, vl_at));
    r.push(0x17 << 24 | model_id);
    r.push(entry(0x81, root_at + 4, ml_at));
    r.push(entry(0xD1, root_at + 5, unit_at));
    r.extend(vl);
    r.extend(ml);
    r.extend([
        3 << 16,
        0x12 << 24 | SPEC_1394TA,
        0x13 << 24 | SW_AVC,
        0x17 << 24 | model_id,
    ]);
    r.iter().flat_map(|x| x.to_be_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_rom_parses() {
        let rom = build(
            0x0080_4500_1234_5678,
            0x008045,
            "DSTEST",
            0x0001,
            "SIM DV CAMCORDER",
        );
        let i = parse(&rom);
        assert_eq!(i.guid, "0080450012345678");
        assert_eq!(i.vendor_id, Some(0x008045));
        assert_eq!(i.vendor_name.as_deref(), Some("DSTEST"));
        assert_eq!(i.model_name.as_deref(), Some("SIM DV CAMCORDER"));
        assert!(i.is_avc());
    }

    #[test]
    fn hostile_roms_do_not_panic() {
        let rom = build(1, 2, "VENDOR", 3, "MODEL");
        let mut x = 7u32;
        for n in 0..3000 {
            let mut r = rom.clone();
            r.truncate(n % (rom.len() + 1));
            for _ in 0..4 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                if !r.is_empty() {
                    let i = x as usize % r.len();
                    r[i] ^= (x >> 8) as u8;
                }
            }
            let _ = parse(&r);
        }
        let _ = parse(&[0xFF; 1024]);
        let _ = parse(&[]);
    }
}
