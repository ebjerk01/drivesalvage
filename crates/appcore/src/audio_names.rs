// SPDX-License-Identifier: GPL-3.0-or-later
//! Album and track names of an audio CD from MusicBrainz, for the track list
//! before a rip (docs/AUDIO.md). Online and opt-in: the lookup sends the
//! disc ID and the track offsets, nothing else; it runs only when the user
//! asks for it. Uses `audio names DEVICE --json` of the CLI library.
//!
//! Provenance: original code over the CLI library's `audio names` command.

use std::path::Path;

use drivesalvage::Done;
use drivesalvage_audio::musicbrainz::Names;
use serde_json::Value;

use crate::Result;

/// What a lookup found, for the page.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Found {
    /// `named`, `needs-a-name` or `not-found`.
    pub status: String,
    pub disc_id: String,
    pub album: String,
    pub artist: String,
    /// Date, country, "disc 1 of 2", "CD stub".
    pub detail: String,
    /// (track number, title, artist) of the chosen release.
    pub tracks: Vec<(u8, String, String)>,
    /// Releases to choose from when several match: one line each.
    pub candidates: Vec<String>,
}

impl Found {
    /// One line for the page.
    pub fn text(&self) -> String {
        match self.status.as_str() {
            "named" => {
                let mut s = format!("MusicBrainz: {} by {}", self.album, self.artist);
                if !self.detail.is_empty() {
                    s.push_str(&format!(" ({})", self.detail));
                }
                s
            }
            "needs-a-name" => format!(
                "MusicBrainz: {} releases match this disc; the CD-TEXT names are kept. \
                 Choose one later with: drivesalvage audio names DEVICE --release N",
                self.candidates.len()
            ),
            _ => "MusicBrainz does not know this disc; the CD-TEXT names are kept".into(),
        }
    }

    /// The title and artist of track `n`, when named.
    pub fn track(&self, n: u8) -> Option<(&str, &str)> {
        self.tracks
            .iter()
            .find(|t| t.0 == n)
            .map(|t| (t.1.as_str(), t.2.as_str()))
    }
}

fn clip(s: &str) -> String {
    s.chars().take(300).collect()
}

/// `audio names --json` output (the envelope or its `result`).
pub fn parse(text: &str) -> Result<Found> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("unreadable answer: {e}"))?;
    let r = if v.get("result").is_some() {
        v["result"].clone()
    } else {
        v
    };
    let n: Names = serde_json::from_value(r).map_err(|e| format!("unexpected answer: {e}"))?;
    let mut f = Found {
        status: clip(&n.status),
        disc_id: clip(&n.disc_id),
        candidates: n
            .candidates
            .iter()
            .take(50)
            .map(|c| clip(&c.summary()))
            .collect(),
        ..Found::default()
    };
    if let Some(r) = &n.release {
        f.album = clip(&r.title);
        f.artist = clip(&r.artist);
        let mut extra: Vec<String> = [&r.date, &r.country]
            .into_iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        if r.discs > 1 {
            extra.push(format!("disc {} of {}", r.disc, r.discs));
        }
        if r.stub {
            extra.push("CD stub".into());
        }
        f.detail = clip(&extra.join(", "));
        f.tracks = r
            .tracks
            .iter()
            .take(99)
            .map(|t| {
                let artist = if t.artist.is_empty() {
                    &r.artist
                } else {
                    &t.artist
                };
                (t.number, clip(&t.title), clip(artist))
            })
            .collect();
    }
    Ok(f)
}

fn checked(d: Done) -> Result<Found> {
    if d.code == 0 {
        parse(&d.out)
    } else {
        Err(crate::human::error(if d.err.trim().is_empty() {
            "the MusicBrainz lookup failed"
        } else {
            &d.err
        }))
    }
}

/// Look the disc in `device` up (reads the TOC, then asks MusicBrainz).
pub fn lookup(device: &Path) -> Result<Found> {
    checked(drivesalvage::api::run(&[
        "audio".into(),
        "names".into(),
        device.display().to_string(),
        "--json".into(),
    ]))
}

/// Look the disc in `device` up and take match `release` (its number in
/// the list of candidates, from 1, or its MusicBrainz release ID).
pub fn lookup_release(device: &Path, release: &str) -> Result<Found> {
    let release = release.trim();
    if release.is_empty()
        || release.len() > 64
        || !release
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(format!("'{release}' is not a release number or ID"));
    }
    checked(drivesalvage::api::run(&[
        "audio".into(),
        "names".into(),
        device.display().to_string(),
        "--release".into(),
        release.into(),
        "--json".into(),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_become_names() {
        let named = r#"{"tool":"drivesalvage","result":{"format":1,"status":"named",
            "disc_id":"abc","toc":"1 2 3","time":"2026-12-23T00:00:00Z",
            "release":{"id":"r1","title":"Demo Album","artist":"The Demos",
              "date":"2001","disc":1,"discs":1,"tracks":[
                {"number":1,"title":"Opening","artist":""},
                {"number":2,"title":"Duet","artist":"Guest"}]}}}"#;
        let f = parse(named).unwrap();
        assert_eq!(f.album, "Demo Album");
        assert_eq!(f.track(1), Some(("Opening", "The Demos")));
        assert_eq!(f.track(2), Some(("Duet", "Guest")));
        assert!(f
            .text()
            .starts_with("MusicBrainz: Demo Album by The Demos (2001"));
        let none = r#"{"format":1,"status":"not-found","disc_id":"abc","toc":"","time":""}"#;
        let f = parse(none).unwrap();
        assert!(f.tracks.is_empty());
        assert!(f.text().contains("does not know"));
        assert!(parse("[1,2]").is_err());
        assert!(lookup_release(Path::new("/dev/null"), "1; rm").is_err());
        assert!(lookup_release(Path::new("/dev/null"), "").is_err());
        assert!(parse("").is_err());
    }
}
