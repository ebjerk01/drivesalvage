// SPDX-License-Identifier: GPL-3.0-or-later
//! Five-byte packs (IEC 61834-4): time code, recording date and time, VAUX
//! and AAUX source and source control.
//!
//! Layouts (bit 7 first), from IEC 61834-4 as described publicly and checked
//! against frames written by ffmpeg's DV encoder:
//! - 13h TITLE TIME CODE: CF, DF, tens of frames (2), units (4); PC, tens of
//!   seconds (3), units; BGF0, tens of minutes (3), units; BGF2, BGF1, tens
//!   of hours (2), units.
//! - 62h/52h REC DATE: DS, TM, time zone (6); 2 reserved, tens of day (2),
//!   units (4); 3 reserved, tens of month (1), units (4); tens of year (4),
//!   units (4).
//! - 63h/53h REC TIME: 2 reserved, tens of frames, units; 1 reserved, tens of
//!   seconds (3), units; 1 reserved, tens of minutes (3), units; 2 reserved,
//!   tens of hours (2), units.
//! - 60h VAUX SOURCE: PC3 = SRC (2), 50/60, STYPE (5).
//! - 61h VAUX SOURCE CONTROL: PC1 = CGMS etc.; PC2 = REC ST, reserved, REC
//!   MODE (2), reserved, DISP (3); PC3 = FF, FS, FC, IL, SF, SC, BCSYS (2).
//! - 50h AAUX SOURCE: PC1 = LF, reserved, AF SIZE (6); PC2 = reserved, CHN
//!   (2), PA, AUDIO MODE (4); PC3 = reserved, ML, 50/60, STYPE (5); PC4 = EF,
//!   TC, SMP (3), QU (3).
//! - 51h AAUX SOURCE CONTROL: PC2 = REC ST, REC END, REC MODE (3), INSERT
//!   CH (3).
//!
//! Provenance: IEC 61834-4 pack layouts as described publicly in ITU-R BT.1618
//! and RFC 6469 (see the crate root), checked against frames written by
//! ffmpeg's DV encoder used as a black box. Original code.

use serde::{Deserialize, Serialize};

use drivesalvage_firewire::avc::TimeCode;

pub const TIMECODE: u8 = 0x13;
pub const AAUX_SOURCE: u8 = 0x50;
pub const AAUX_CONTROL: u8 = 0x51;
pub const AAUX_DATE: u8 = 0x52;
pub const AAUX_TIME: u8 = 0x53;
pub const VAUX_SOURCE: u8 = 0x60;
pub const VAUX_CONTROL: u8 = 0x61;
pub const VAUX_DATE: u8 = 0x62;
pub const VAUX_TIME: u8 = 0x63;
pub const NONE: u8 = 0xFF;

fn bcd(b: u8, tens_mask: u8, max: u8) -> Option<u8> {
    let t = (b >> 4) & tens_mask;
    let u = b & 0x0F;
    if u > 9 {
        return None;
    }
    let v = t * 10 + u;
    (v <= max).then_some(v)
}

fn to_bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

/// Time code pack.
pub fn timecode(p: &[u8]) -> Option<TimeCode> {
    if p[0] != TIMECODE || p[1..5].iter().all(|&b| b == 0xFF) {
        return None;
    }
    Some(TimeCode {
        f: bcd(p[1], 0x3, 29)?,
        s: bcd(p[2], 0x7, 59)?,
        m: bcd(p[3], 0x7, 59)?,
        h: bcd(p[4], 0x3, 23)?,
    })
}

pub fn encode_timecode(t: Option<TimeCode>) -> [u8; 5] {
    match t {
        None => [TIMECODE, 0xFF, 0xFF, 0xFF, 0xFF],
        Some(t) => [
            TIMECODE,
            to_bcd(t.f),
            0x80 | to_bcd(t.s),
            0x80 | to_bcd(t.m),
            0xC0 | to_bcd(t.h),
        ],
    }
}

/// A recording date and time (seconds resolution).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RecDateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl RecDateTime {
    /// Seconds since 1970-01-01 (proleptic Gregorian, no time zone).
    pub fn epoch(self) -> i64 {
        let (y, m) = if self.month <= 2 {
            (i64::from(self.year) - 1, i64::from(self.month) + 9)
        } else {
            (i64::from(self.year), i64::from(self.month) - 3)
        };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * m + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        days * 86_400
            + i64::from(self.hour) * 3600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    pub fn from_epoch(t: i64) -> RecDateTime {
        let days = t.div_euclid(86_400);
        let secs = t.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        RecDateTime {
            year: y as u16,
            month: m as u8,
            day: d as u8,
            hour: (secs / 3600) as u8,
            minute: (secs / 60 % 60) as u8,
            second: (secs % 60) as u8,
        }
    }

    /// `2009-07-14_15-32-10` (for file names).
    pub fn file_stem(self) -> String {
        format!(
            "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// ISO 8601 without a zone (`2009-07-14T15:32:10`).
    pub fn iso(self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

impl std::fmt::Display for RecDateTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// (year, month, day) from a date pack (62h or 52h).
pub fn date(p: &[u8]) -> Option<(u16, u8, u8)> {
    if p[0] != VAUX_DATE && p[0] != AAUX_DATE {
        return None;
    }
    let day = bcd(p[2], 0x3, 31).filter(|&d| d >= 1)?;
    let month = bcd(p[3], 0x1, 12).filter(|&m| m >= 1)?;
    let yy = bcd(p[4], 0xF, 99)?;
    let year = if yy < 75 {
        2000 + u16::from(yy)
    } else {
        1900 + u16::from(yy)
    };
    Some((year, month, day))
}

/// (hour, minute, second) from a time pack (63h or 53h).
pub fn time(p: &[u8]) -> Option<(u8, u8, u8)> {
    if p[0] != VAUX_TIME && p[0] != AAUX_TIME {
        return None;
    }
    Some((
        bcd(p[4], 0x3, 23)?,
        bcd(p[3], 0x7, 59)?,
        bcd(p[2], 0x7, 59)?,
    ))
}

pub fn encode_date(id: u8, d: Option<RecDateTime>) -> [u8; 5] {
    match d {
        None => [id, 0xFF, 0xFF, 0xFF, 0xFF],
        Some(d) => [
            id,
            0xFF,
            0xC0 | to_bcd(d.day),
            0xE0 | to_bcd(d.month),
            to_bcd((d.year % 100) as u8),
        ],
    }
}

pub fn encode_time(id: u8, d: Option<RecDateTime>) -> [u8; 5] {
    match d {
        None => [id, 0xFF, 0xFF, 0xFF, 0xFF],
        Some(d) => [
            id,
            0xFF,
            0x80 | to_bcd(d.second),
            0x80 | to_bcd(d.minute),
            0xC0 | to_bcd(d.hour),
        ],
    }
}

/// Picture aspect ratio from VAUX SOURCE CONTROL DISP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Aspect {
    #[serde(rename = "4:3")]
    FourThree,
    #[serde(rename = "16:9")]
    SixteenNine,
}

impl Aspect {
    pub fn name(self) -> &'static str {
        match self {
            Aspect::FourThree => "4:3",
            Aspect::SixteenNine => "16:9",
        }
    }
}

/// VAUX SOURCE CONTROL: (aspect, interlaced, recording start).
pub fn vaux_control(p: &[u8]) -> Option<(Aspect, bool, bool)> {
    if p[0] != VAUX_CONTROL || p[2] == 0xFF && p[3] == 0xFF {
        return None;
    }
    // DISP 010b (SMPTE 314M; ffmpeg's encoder) or 111b (IEC 61834 full 16:9).
    let aspect = match p[2] & 7 {
        0b010 | 0b111 => Aspect::SixteenNine,
        _ => Aspect::FourThree,
    };
    Some((aspect, p[3] & 0x10 != 0, p[2] & 0x80 == 0))
}

/// Audio parameters from AAUX SOURCE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AudioInfo {
    /// Sampling rate in Hz.
    pub rate: u32,
    /// 16 (linear) or 12 (nonlinear).
    pub bits: u8,
    /// Channels recorded on tape: 2 (16-bit) or 4 (12-bit, two stereo pairs).
    pub channels: u8,
    /// Samples per channel in this frame.
    pub samples: u16,
    /// Audio locked to video.
    pub locked: bool,
}

/// Smallest AF SIZE base for (rate, 50 Hz system).
pub fn af_base(rate: u32, pal: bool) -> u16 {
    match (rate, pal) {
        (48000, true) => 1896,
        (44100, true) => 1742,
        (32000, true) => 1264,
        (48000, false) => 1580,
        (44100, false) => 1452,
        (32000, false) => 1053,
        _ => 0,
    }
}

pub fn aaux_source(p: &[u8], pal: bool) -> Option<AudioInfo> {
    if p[0] != AAUX_SOURCE || p[1..5].iter().all(|&b| b == 0xFF) {
        return None;
    }
    let rate = match p[4] >> 3 & 7 {
        0 => 48000,
        1 => 44100,
        2 => 32000,
        _ => return None,
    };
    let bits = match p[4] & 7 {
        0 => 16,
        1 => 12,
        _ => return None,
    };
    let samples = af_base(rate, pal) + u16::from(p[1] & 0x3F);
    Some(AudioInfo {
        rate,
        bits,
        channels: if bits == 12 { 4 } else { 2 },
        samples,
        locked: p[1] & 0x80 == 0,
    })
}

/// AAUX SOURCE for our encoder. `second_half`: the pack in sequences of the
/// second channel (pair).
pub fn encode_aaux_source(a: &AudioInfo, pal: bool, second_half: bool) -> [u8; 5] {
    let af = (a.samples - af_base(a.rate, pal)) as u8 & 0x3F;
    let smp = match a.rate {
        48000 => 0,
        44100 => 1,
        _ => 2,
    };
    let qu = if a.bits == 12 { 1 } else { 0 };
    let (chn, mode) = if a.bits == 12 {
        (1u8, if second_half { 1u8 } else { 0 })
    } else {
        (0, u8::from(second_half))
    };
    [
        AAUX_SOURCE,
        u8::from(!a.locked) << 7 | 0x40 | af,
        chn << 5 | mode,
        0xC0 | u8::from(pal) << 5 | if a.bits == 12 { 0x02 } else { 0 },
        0x80 | smp << 3 | qu,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_seen_in_ffmpeg_output_decode() {
        // Bytes observed in a frame ffmpeg wrote with -timecode 01:02:03:04
        // and creation_time 2009-07-14T15:32:10.
        assert_eq!(
            timecode(&[0x13, 0x04, 0x83, 0x82, 0xC1])
                .unwrap()
                .to_string(),
            "01:02:03:04"
        );
        assert_eq!(date(&[0x62, 0xFF, 0xD4, 0x07, 0x09]), Some((2009, 7, 14)));
        assert_eq!(time(&[0x63, 0xFF, 0x90, 0xB2, 0xD5]), Some((15, 32, 10)));
        let a = aaux_source(&[0x50, 0xD8, 0x00, 0xE0, 0x80], true).unwrap();
        assert_eq!((a.rate, a.bits, a.samples), (48000, 16, 1920));
        let (asp, il, _) = vaux_control(&[0x61, 0x3F, 0xCA, 0xFC, 0xFF]).unwrap();
        assert_eq!(asp, Aspect::SixteenNine);
        assert!(il);
        assert_eq!(
            vaux_control(&[0x61, 0x3F, 0xC8, 0xFC, 0xFF]).unwrap().0,
            Aspect::FourThree
        );
    }

    #[test]
    fn encoders_roundtrip() {
        let d = RecDateTime {
            year: 2004,
            month: 12,
            day: 31,
            hour: 23,
            minute: 59,
            second: 58,
        };
        assert_eq!(RecDateTime::from_epoch(d.epoch()), d);
        assert_eq!(date(&encode_date(VAUX_DATE, Some(d))), Some((2004, 12, 31)));
        assert_eq!(time(&encode_time(AAUX_TIME, Some(d))), Some((23, 59, 58)));
        let t = TimeCode {
            h: 0,
            m: 59,
            s: 7,
            f: 24,
        };
        assert_eq!(timecode(&encode_timecode(Some(t))), Some(t));
        let a = AudioInfo {
            rate: 32000,
            bits: 12,
            channels: 4,
            samples: 1280,
            locked: true,
        };
        assert_eq!(
            aaux_source(&encode_aaux_source(&a, true, false), true),
            Some(a)
        );
        assert_eq!(d.file_stem(), "2004-12-31_23-59-58");
    }
}
