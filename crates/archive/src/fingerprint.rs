// SPDX-License-Identifier: GPL-3.0-or-later
//! Disc identity: which archived disc is this?
//!
//! A fingerprint is computed before a disc is read, from what the drive
//! reports and a few sectors:
//!
//! - the table of contents: medium, capacity, every track's number, session,
//!   start and type, each session's lead-out;
//! - the ISO 9660 primary volume descriptor's identifiers and dates (data
//!   discs);
//! - a SHA-256 of the first sectors of user data (by default 1 MiB).
//!
//! The **key** is a SHA-256 of the first two (the layout); two discs with the
//! same key are the same disc if their data hashes agree, or if either hash
//! could not be completed (a damaged start of the disc). Re-inserting a damaged
//! disc is so still recognised.
//!
//! Provenance: original code. Primary volume descriptor layout from ECMA-119
//! (4th edition) 8.4: Standard Identifier `CD001` (BP 2-6), Volume Identifier
//! (BP 41-72), Volume Space Size (BP 81-88, both-byte order), Volume Set,
//! Publisher, Data Preparer and Application Identifiers (BP 191-702), Volume
//! Creation and Modification Date and Time (BP 814-847) in the 17-byte format
//! of 8.4.26.1.

use serde::{Deserialize, Serialize};

use crate::fsutil::sha256;

/// One TOC track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TocTrack {
    pub number: u8,
    pub session: u8,
    pub start: i64,
    /// Data track (else audio).
    pub data: bool,
}

/// What the primary volume descriptor says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub set: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub publisher: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub preparer: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub application: String,
    /// Volume creation date, ISO 8601 (`2004-07-15T12:30:00+02:00`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    pub blocks: u32,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b)
        .trim_end_matches([' ', '\0'])
        .trim()
        .to_owned()
}

/// ECMA-119 8.4.26.1: 16 ASCII digits and a signed offset in 15-minute
/// steps. All zeros (or anything not digits) means "not specified".
fn date(b: &[u8]) -> Option<String> {
    if b.len() < 17 || !b[..16].iter().all(u8::is_ascii_digit) || b[..14].iter().all(|&c| c == b'0')
    {
        return None;
    }
    let s = std::str::from_utf8(&b[..16]).ok()?;
    let off = i32::from(b[16] as i8) * 15;
    let (sign, off) = if off < 0 { ('-', -off) } else { ('+', off) };
    Some(format!(
        "{}-{}-{}T{}:{}:{}{sign}{:02}:{:02}",
        &s[0..4],
        &s[4..6],
        &s[6..8],
        &s[8..10],
        &s[10..12],
        &s[12..14],
        off / 60,
        off % 60
    ))
}

/// Parses a primary volume descriptor (the 2048-byte sector at LBA 16 of a
/// data track). `None` if it is not one.
pub fn parse_pvd(s: &[u8]) -> Option<Volume> {
    if s.len() < 2048 || s[0] != 1 || &s[1..6] != b"CD001" {
        return None;
    }
    Some(Volume {
        id: text(&s[40..72]),
        set: text(&s[190..318]),
        publisher: text(&s[318..446]),
        preparer: text(&s[446..574]),
        application: text(&s[574..702]),
        created: date(&s[813..830]),
        modified: date(&s[830..847]),
        blocks: u32::from_le_bytes([s[80], s[81], s[82], s[83]]),
    })
}

/// A disc's identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    /// SHA-256 of [`Fingerprint::layout`], hex.
    pub key: String,
    /// The canonical layout text the key is made from.
    pub layout: String,
    /// SHA-256 of the first user-data sectors, hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_sha256: Option<String>,
    /// Sectors hashed.
    #[serde(default)]
    pub data_sectors: u32,
    /// Every sector wanted could be read (else the hash is only a hint).
    #[serde(default)]
    pub data_complete: bool,
}

impl Fingerprint {
    /// The fingerprint of a disc: medium (`cd`, `dvd`, `bd`), capacity in
    /// sectors, TOC, the sessions' lead-outs, the volume descriptor and the data
    /// hash `(sha256, sectors, complete)`.
    pub fn new(
        medium: &str,
        capacity: u64,
        tracks: &[TocTrack],
        leadouts: &[i64],
        volume: Option<&Volume>,
        data: Option<(String, u32, bool)>,
    ) -> Fingerprint {
        let mut layout = format!("medium={medium};capacity={capacity};tracks=");
        for (i, t) in tracks.iter().enumerate() {
            if i > 0 {
                layout.push(',');
            }
            layout.push_str(&format!(
                "{}/{}@{}{}",
                t.number,
                t.session,
                t.start,
                if t.data { "d" } else { "a" }
            ));
        }
        layout.push_str(";leadouts=");
        layout.push_str(
            &leadouts
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(","),
        );
        if let Some(v) = volume {
            layout.push_str(&format!(
                ";volume={}|{}|{}|{}|{}",
                v.id,
                v.set,
                v.created.as_deref().unwrap_or(""),
                v.modified.as_deref().unwrap_or(""),
                v.blocks
            ));
        }
        let (data_sha256, data_sectors, data_complete) = match data {
            Some((h, n, c)) => (Some(h), n, c),
            None => (None, 0, false),
        };
        Fingerprint {
            key: sha256(layout.as_bytes()),
            layout,
            data_sha256,
            data_sectors,
            data_complete,
        }
    }

    /// Whether `other` is the same disc (see the module documentation).
    pub fn same_disc(&self, other: &Fingerprint) -> bool {
        if self.key != other.key {
            return false;
        }
        match (&self.data_sha256, &other.data_sha256) {
            (Some(a), Some(b)) if self.data_complete && other.data_complete => {
                a == b && self.data_sectors == other.data_sectors
            }
            _ => true,
        }
    }

    /// The short id stem of a disc: the first 12 hex digits of the key.
    pub fn stem(&self) -> &str {
        &self.key[..self.key.len().min(12)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn pvd(id: &str, created: &[u8; 17]) -> Vec<u8> {
        let mut s = vec![0u8; 2048];
        s[0] = 1;
        s[1..6].copy_from_slice(b"CD001");
        s[6] = 1;
        s[40..72].fill(b' ');
        s[40..40 + id.len()].copy_from_slice(id.as_bytes());
        s[80..84].copy_from_slice(&1234u32.to_le_bytes());
        s[190..318].fill(b' ');
        s[813..830].copy_from_slice(created);
        s
    }

    #[test]
    fn pvd_fields() {
        let s = pvd("HOLIDAY_2004", b"2004071512300000\x08");
        let v = parse_pvd(&s).unwrap();
        assert_eq!(v.id, "HOLIDAY_2004");
        assert_eq!(v.set, "");
        assert_eq!(v.blocks, 1234);
        assert_eq!(v.created.as_deref(), Some("2004-07-15T12:30:00+02:00"));
        assert_eq!(v.modified, None);
        let s = pvd("X", b"0000000000000000\0");
        assert_eq!(parse_pvd(&s).unwrap().created, None);
        let mut s = pvd("X", b"2004071512300000\xfc");
        assert_eq!(
            parse_pvd(&s).unwrap().created.as_deref(),
            Some("2004-07-15T12:30:00-01:00")
        );
        s[1] = b'X';
        assert!(parse_pvd(&s).is_none());
        assert!(parse_pvd(&s[..100]).is_none());
    }

    #[test]
    fn hostile_pvds_do_not_panic() {
        let mut seed = 0x1234_5678u32;
        for _ in 0..2000 {
            let mut s = pvd("X", b"2004071512300000\x08");
            for _ in 0..40 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let i = (seed >> 8) as usize % s.len();
                s[i] = (seed >> 3) as u8;
            }
            let _ = parse_pvd(&s);
            let n = (seed as usize) % 2049;
            let _ = parse_pvd(&s[..n]);
        }
    }

    #[test]
    fn identity_rules() {
        let t = [TocTrack {
            number: 1,
            session: 1,
            start: 0,
            data: true,
        }];
        let v = parse_pvd(&pvd("A", b"2004071512300000\x08")).unwrap();
        let a = Fingerprint::new(
            "cd",
            1000,
            &t,
            &[1000],
            Some(&v),
            Some(("h1".into(), 512, true)),
        );
        let b = Fingerprint::new(
            "cd",
            1000,
            &t,
            &[1000],
            Some(&v),
            Some(("h1".into(), 512, true)),
        );
        let c = Fingerprint::new(
            "cd",
            1000,
            &t,
            &[1000],
            Some(&v),
            Some(("h2".into(), 512, true)),
        );
        let d = Fingerprint::new(
            "cd",
            1000,
            &t,
            &[1000],
            Some(&v),
            Some(("h3".into(), 100, false)),
        );
        let e = Fingerprint::new("cd", 1001, &t, &[1001], Some(&v), None);
        assert!(a.same_disc(&b));
        assert!(!a.same_disc(&c), "same layout, different data");
        assert!(a.same_disc(&d), "a damaged start still matches");
        assert!(!a.same_disc(&e));
        assert_eq!(a.stem().len(), 12);
        assert!(a.layout.contains("tracks=1/1@0d"));
    }
}
