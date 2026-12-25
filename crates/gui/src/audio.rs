// SPDX-License-Identifier: GPL-3.0-or-later
//! The Audio CD page's state: the optical drives, the disc's tracks with
//! CD-TEXT and (opt-in) MusicBrainz names, the rip settings, the live
//! per-track state and sector map of a secure rip, and its result.
//! Toolkit-free; the rip itself is appcore's (`audio::rip`).
//!
//! Provenance: original code over appcore's `audio` and `audio_names`.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::audio::{self as core, Disc, Live, Offset, RipOptions, Ripped, MODES};
use drivesalvage_appcore::audio_names::Found;
use serde_json::Value;

use crate::backup::Tone;
use crate::drives::{Device, Kind};
use crate::map::{Cell, SectorMap};

/// The largest read offset the engine takes (one second of samples).
pub const MAX_OFFSET: i32 = 588 * 75;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Ripping,
    Stopping,
    /// Every track confirmed.
    Done,
    /// Finished, but some positions could not be confirmed.
    Problems,
    Failed,
}

/// One row of the track list.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrackRow {
    pub number: u8,
    pub title: String,
    pub artist: String,
    pub length: String,
    /// Plain words; empty before a rip.
    pub status: String,
    pub tone: Tone,
    /// 0..1 during and after a rip; negative when there is none.
    pub progress: f32,
    /// The track's checksums after the rip.
    pub crc: String,
    /// Pregap, ISRC, pre-emphasis; or the suspicious positions.
    pub note: String,
    pub audio: bool,
}

#[derive(Debug, Default)]
pub struct Audio {
    pub drives: Vec<Device>,
    pub loaded: bool,
    selected: Option<usize>,
    pub disc: Option<Disc>,
    pub disc_error: Option<String>,
    pub reading: bool,
    /// MusicBrainz (online, opt-in): look names up, and keep them with the
    /// rip.
    pub musicbrainz: bool,
    pub found: Option<Found>,
    pub names_error: Option<String>,
    pub naming: bool,
    /// Several releases matched: one line each, and the one chosen.
    pub candidates: Vec<String>,
    pub release: Option<usize>,
    /// Index into [`MODES`].
    pub mode: usize,
    /// The drive database's read offset (else `manual`).
    pub use_db: bool,
    pub manual: i32,
    pub flac: bool,
    /// AccurateRip lookup (online, opt-in).
    pub accuraterip: bool,
    pub folder: Option<PathBuf>,
    pub name: String,
    pub name_edited: bool,
    pub phase: Phase,
    pub live: Option<Live>,
    pub fraction: Option<f64>,
    pub pass: String,
    pub ripped: Option<Ripped>,
    /// The rip's name and mode (for the report and the map).
    rip: Option<(String, usize)>,
    pub error: Option<String>,
    /// "Stopped; nothing was kept".
    pub note: Option<String>,
    /// The selected track row.
    pub track: usize,
    pub verified: Option<(bool, String)>,
    pub verifying: bool,
}

/// One word for a track status (the badge).
pub fn badge_word(s: &str) -> &'static str {
    match s {
        "" => "",
        "waiting" => "WAITING",
        "reading" => "READING",
        "re-reading" => "RE-READING",
        "read errors" => "ERRORS",
        "tested" => "TESTED",
        "copied" => "COPIED",
        "data" => "DATA",
        s if s.ends_with(" done") => "READ",
        s if s.starts_with("ok") => "OK",
        s if s.starts_with("suspicious") => "SUSPICIOUS",
        "test and copy differ" => "DIFFER",
        _ => "CHECK",
    }
}

impl TrackRow {
    pub fn badge(&self) -> &'static str {
        badge_word(&self.status)
    }

    /// The line under the title: the artist, a finished status with
    /// details (AccurateRip, positions), pregap/ISRC or suspicious
    /// positions.
    pub fn line2(&self) -> String {
        let mut p: Vec<&str> = Vec::new();
        if !self.artist.is_empty() {
            p.push(&self.artist);
        }
        if self.status.contains(" · ") || self.status.contains('(') {
            p.push(&self.status);
        }
        if !self.note.is_empty() {
            p.push(&self.note);
        }
        p.join(" · ")
    }
}

/// The tone of a track status word.
pub fn status_tone(s: &str) -> Tone {
    match s {
        "" | "waiting" | "tested" | "copied" => Tone::Neutral,
        "reading" | "re-reading" => Tone::Accent,
        "read errors" => Tone::Warn,
        s if s.starts_with("ok") => Tone::Good,
        s if s.ends_with(" done") => Tone::Neutral,
        s if s.starts_with("suspicious") || s == "test and copy differ" => Tone::Bad,
        _ => Tone::Unknown,
    }
}

/// A finished track's checksums: `"1A2B3C4D (test = copy)"`.
pub fn crc_text(t: &Value) -> String {
    let test = t["test_crc"].as_str();
    let copy = t["copy_crc"].as_str().unwrap_or_default();
    match test {
        Some(x) if x.eq_ignore_ascii_case(copy) => format!("{copy} (test = copy)"),
        Some(x) => format!("test {x} ≠ copy {copy}"),
        None => copy.to_owned(),
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    crate::human::plural(n as u64, one, many)
}

impl Audio {
    pub fn new(flac: bool, folder: Option<PathBuf>) -> Audio {
        Audio {
            flac,
            folder,
            use_db: true,
            ..Audio::default()
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Ripping | Phase::Stopping)
    }

    pub fn current(&self) -> Option<usize> {
        self.selected
    }

    pub fn device(&self) -> Option<&Device> {
        self.drives.get(self.selected?)
    }

    fn node(&self) -> Option<PathBuf> {
        self.device().map(|d| d.node.clone())
    }

    fn clear_disc(&mut self) {
        self.disc = None;
        self.disc_error = None;
        self.found = None;
        self.names_error = None;
        self.naming = false;
        self.candidates.clear();
        self.release = None;
        self.reading = false;
        self.track = 0;
        if !self.busy() {
            self.phase = Phase::Idle;
            self.live = None;
            self.ripped = None;
            self.error = None;
            self.note = None;
            // `verified` stays: it is about a rip file the user chose
            // ("Verify a rip…"), not the disc in the drive. A drive list
            // that arrives after the verdict used to wipe it.
            self.fraction = None;
        }
    }

    /// A new drive list (only optical drives are kept). Returns the drive
    /// whose disc to read, when that changed.
    pub fn set_drives(&mut self, list: Vec<Device>) -> Option<PathBuf> {
        self.loaded = true;
        let old = self.node();
        self.drives = list
            .into_iter()
            .filter(|d| d.kind == Kind::Optical)
            .take(64)
            .collect();
        self.selected = old
            .as_ref()
            .and_then(|n| self.drives.iter().position(|d| &d.node == n))
            .or((!self.drives.is_empty()).then_some(0));
        let now = self.node();
        if self.busy() {
            return None;
        }
        let unread = self.disc.is_none() && !self.reading && self.disc_error.is_none();
        if now != old || unread {
            self.clear_disc();
            self.reading = now.is_some();
            return now;
        }
        None
    }

    /// Choose drive `i`; returns it when its disc is to be read.
    pub fn select(&mut self, i: usize) -> Option<PathBuf> {
        if self.busy() || i >= self.drives.len() || Some(i) == self.selected {
            return None;
        }
        self.selected = Some(i);
        self.clear_disc();
        self.reading = true;
        self.node()
    }

    /// Read the disc again (a new disc in the tray).
    pub fn again(&mut self) -> Option<PathBuf> {
        if self.busy() {
            return None;
        }
        let n = self.node()?;
        self.clear_disc();
        self.reading = true;
        Some(n)
    }

    /// The disc in `node` was read. Late answers (another drive chosen
    /// since) are dropped.
    pub fn set_disc(&mut self, node: &Path, r: Result<Disc, String>) -> bool {
        if !self.reading || self.node().as_deref() != Some(node) {
            return false;
        }
        self.reading = false;
        match r {
            Ok(d) => {
                if !self.name_edited {
                    self.name = core::default_name(&d);
                }
                self.use_db = d.db_offset.is_some();
                self.disc = Some(d);
            }
            Err(e) => self.disc_error = Some(e),
        }
        true
    }

    /// Start a MusicBrainz lookup of the disc shown; returns its drive.
    pub fn ask_names(&mut self) -> Option<PathBuf> {
        if !self.musicbrainz || self.naming || self.disc.is_none() || self.found.is_some() {
            return None;
        }
        self.naming = true;
        self.names_error = None;
        self.node()
    }

    /// Choose match `i` of several (from 0): its drive and its number for
    /// the lookup.
    pub fn ask_release(&mut self, i: usize) -> Option<(PathBuf, String)> {
        if self.naming || i >= self.candidates.len() || self.busy() {
            return None;
        }
        self.naming = true;
        self.names_error = None;
        self.release = Some(i);
        Some((self.node()?, (i + 1).to_string()))
    }

    pub fn set_names(&mut self, node: &Path, r: Result<Found, String>) -> bool {
        if !self.naming || self.node().as_deref() != Some(node) {
            return false;
        }
        self.naming = false;
        match r {
            Ok(mut f) => {
                if f.candidates.is_empty() {
                    // A chosen match: the others stay offered.
                    f.candidates = self.candidates.clone();
                } else {
                    self.candidates = f.candidates.clone();
                    if f.status != "named" {
                        self.release = None;
                    }
                }
                if !self.name_edited && f.status == "named" {
                    self.name =
                        drivesalvage_appcore::safe_label(&format!("{} - {}", f.artist, f.album));
                }
                self.found = Some(f);
            }
            Err(e) => self.names_error = Some(e),
        }
        true
    }

    pub fn set_name(&mut self, s: &str) {
        self.name = s.chars().filter(|c| !c.is_control()).take(100).collect();
        self.name_edited = true;
    }

    pub fn set_manual(&mut self, v: i32) {
        self.manual = v.clamp(-MAX_OFFSET, MAX_OFFSET);
    }

    pub fn offset(&self) -> Result<Offset, String> {
        if !self.use_db {
            return Ok(Offset::Manual(self.manual.clamp(-MAX_OFFSET, MAX_OFFSET)));
        }
        match self.disc.as_ref().map(|d| d.db_offset.is_some()) {
            Some(false) => Err(
                "The drive database has no read offset for this drive: turn off \
                 \"Drive database offset\" and enter the offset"
                    .into(),
            ),
            _ => Ok(Offset::Database),
        }
    }

    /// What the offset setting means for this drive.
    pub fn offset_text(&self) -> String {
        match self.disc.as_ref().and_then(|d| d.db_offset.as_ref()) {
            Some((o, name)) if self.use_db => {
                format!("{o:+} samples, from the drive database ({name})")
            }
            Some((o, _)) => format!("The drive database says {o:+} samples"),
            None if self.disc.is_some() => "The drive database has no read offset for this \
                 drive. Enter it; 0 rips without correction (AccurateRip will not match)."
                .into(),
            None => String::new(),
        }
    }

    pub fn has_db_offset(&self) -> bool {
        self.disc.as_ref().is_some_and(|d| d.db_offset.is_some())
    }

    /// Why a rip cannot start now, in plain words.
    pub fn blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A rip is running".into());
        }
        if self.device().is_none() {
            return Some(if self.loaded {
                "No optical drive found".into()
            } else {
                "Looking for drives…".into()
            });
        }
        if self.reading {
            return Some("Reading the disc…".into());
        }
        let Some(d) = &self.disc else {
            return Some(if self.disc_error.is_some() {
                "No audio CD could be read in this drive".into()
            } else {
                "Insert an audio CD, then press Read disc".into()
            });
        };
        if !d.tracks.iter().any(|t| t.audio) {
            return Some("This disc has no audio tracks".into());
        }
        if self.folder.is_none() {
            return Some("Choose the folder the rip goes to".into());
        }
        if self.name.trim().is_empty() {
            return Some("Enter a name for the rip".into());
        }
        self.offset().err()
    }

    pub fn options(&self) -> Option<RipOptions> {
        if self.blocker().is_some() {
            return None;
        }
        Some(RipOptions {
            device: self.node()?,
            dir: self.folder.clone()?,
            name: drivesalvage_appcore::safe_label(self.name.trim()),
            mode: MODES[self.mode.min(MODES.len() - 1)].0.into(),
            flac: self.flac,
            offset: self.offset().ok()?,
            accuraterip: self.accuraterip,
            names: self.musicbrainz,
        })
    }

    /// Start a rip: the options and the disc for the worker.
    pub fn start(&mut self) -> Option<(RipOptions, Disc)> {
        let o = self.options()?;
        let d = self.disc.clone()?;
        self.phase = Phase::Ripping;
        self.live = Some(Live::new(&d));
        self.fraction = Some(0.0);
        self.pass = "Starting".into();
        self.ripped = None;
        self.error = None;
        self.note = None;
        self.verified = None;
        self.rip = Some((o.name.clone(), self.mode));
        Some((o, d))
    }

    /// Ask the rip to stop (nothing is kept).
    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Ripping {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    pub fn set_live(&mut self, l: Live) {
        if self.busy() {
            self.live = Some(l);
        }
    }

    pub fn set_progress(&mut self, f: Option<f64>, pass: &str) {
        if self.busy() {
            self.fraction = f.map(|f| f.clamp(0.0, 1.0));
            self.pass = pass.chars().take(200).collect();
        }
    }

    pub fn finish(&mut self, r: Result<Ripped, String>) {
        if !self.busy() {
            return;
        }
        self.fraction = None;
        match r {
            Ok(r) => {
                self.phase = if r.ok && r.result["status"] == "ok" {
                    Phase::Done
                } else {
                    Phase::Problems
                };
                self.live = Some(r.live.clone());
                self.ripped = Some(r);
            }
            Err(e) if self.phase == Phase::Stopping || e.starts_with("Cancelled") => {
                self.phase = Phase::Idle;
                self.live = None;
                self.note = Some(e);
            }
            Err(e) => {
                self.phase = Phase::Failed;
                self.error = Some(e);
            }
        }
    }

    /// The finished rip's report (for Verify).
    pub fn report(&self) -> Option<PathBuf> {
        let r = self.ripped.as_ref()?;
        let (name, _) = self.rip.as_ref()?;
        Some(r.dir.join(format!("{name}.json")))
    }

    /// The verdict of "Verify a rip…" (an earlier rip, any disc).
    pub fn set_verified(&mut self, r: Result<(bool, String), String>) {
        self.verifying = false;
        self.verified = Some(r.unwrap_or_else(|e| (false, e)));
    }

    /// The album and artist shown above the tracks.
    pub fn album(&self) -> (String, String) {
        let Some(d) = &self.disc else {
            return (String::new(), String::new());
        };
        if let Some(f) = self.found.as_ref().filter(|f| f.status == "named") {
            return (f.album.clone(), f.artist.clone());
        }
        (
            d.title.clone().unwrap_or_else(|| "Audio CD".into()),
            d.performer.clone().unwrap_or_default(),
        )
    }

    pub fn names_text(&self) -> String {
        if self.naming {
            return "Asking MusicBrainz…".into();
        }
        if let Some(f) = self.found.as_ref().filter(|f| f.status == "needs-a-name") {
            if self.names_error.is_none() {
                return format!(
                    "MusicBrainz: {} releases match this disc; choose one below (the CD-TEXT names are kept until then)",
                    f.candidates.len()
                );
            }
        }
        if let (Some(f), Some(_)) = (&self.found, self.release) {
            if f.status == "named" && self.names_error.is_none() {
                return format!("{} · one of {} matches", f.text(), self.candidates.len());
            }
        }
        if let Some(e) = &self.names_error {
            return format!("MusicBrainz lookup failed: {e}");
        }
        if let Some(f) = &self.found {
            return f.text();
        }
        match &self.disc {
            Some(d) if d.title.is_some() => "Names from the disc's CD-TEXT".into(),
            Some(_) => "The disc has no CD-TEXT".into(),
            None => String::new(),
        }
    }

    /// The track list.
    pub fn rows(&self) -> Vec<TrackRow> {
        let Some(d) = &self.disc else {
            return Vec::new();
        };
        let result = self
            .ripped
            .as_ref()
            .and_then(|r| r.result["tracks"].as_array());
        d.tracks
            .iter()
            .take(99)
            .map(|t| {
                let named = self.found.as_ref().and_then(|f| f.track(t.number));
                let title = named
                    .map(|n| n.0.to_owned())
                    .or_else(|| t.title.clone())
                    .unwrap_or_else(|| format!("Track {}", t.number));
                let artist = named
                    .map(|n| n.1.to_owned())
                    .or_else(|| t.performer.clone())
                    .or_else(|| d.performer.clone())
                    .unwrap_or_default();
                let mut extra: Vec<String> = core::track_subtitle(t)
                    .split(" · ")
                    .skip(1)
                    .map(str::to_owned)
                    .collect();
                if !t.audio {
                    return TrackRow {
                        number: t.number,
                        title,
                        artist,
                        length: core::duration(t.sectors()),
                        status: "data".into(),
                        tone: Tone::Neutral,
                        progress: -1.0,
                        crc: String::new(),
                        note: extra.join(" · "),
                        audio: false,
                    };
                }
                let live = self
                    .live
                    .as_ref()
                    .and_then(|l| l.tracks.iter().find(|x| x.number == t.number));
                let status = live.map(|l| l.status.clone()).unwrap_or_default();
                let progress = live.map_or(-1.0, |l| {
                    let at = self.live.as_ref().and_then(|l| l.at);
                    match (l.status.as_str(), at) {
                        ("waiting", _) => 0.0,
                        ("reading" | "re-reading" | "read errors", Some(a))
                            if a >= l.start && a < l.end =>
                        {
                            ((a - l.start) as f32 / (l.end - l.start).max(1) as f32).clamp(0.0, 1.0)
                        }
                        _ => 1.0,
                    }
                });
                if let Some(l) = live.filter(|l| !l.suspicious.is_empty()) {
                    extra = l.suspicious.clone();
                }
                let crc = result
                    .and_then(|v| {
                        v.iter()
                            .find(|x| x["number"].as_u64() == Some(u64::from(t.number)))
                    })
                    .map(crc_text)
                    .unwrap_or_default();
                TrackRow {
                    number: t.number,
                    title,
                    artist,
                    length: core::duration(t.sectors()),
                    tone: status_tone(&status),
                    status,
                    progress,
                    crc,
                    note: extra.join(" · "),
                    audio: true,
                }
            })
            .collect()
    }

    /// The rip as a sector map: read, re-read (doubtful sectors read again:
    /// C2 errors, read failures or test/copy differences), failed and
    /// unconfirmed positions.
    pub fn map(&self) -> Option<SectorMap> {
        let live = self.live.as_ref()?;
        let start = live.tracks.iter().map(|t| t.start).min()?.max(0) as u64;
        let end = live.tracks.iter().map(|t| t.end).max()?.max(0) as u64;
        if end <= start {
            return None;
        }
        let mut m = SectorMap::new(start..end, 2352);
        let burst = self
            .rip
            .as_ref()
            .is_some_and(|(_, mode)| MODES.get(*mode).is_some_and(|m| m.0 == "burst"));
        // In the first pass the read head splits read from not yet read.
        let first = live.pass == "test" || (burst && live.pass == "copy");
        let pos = |a: i64| a.max(0) as u64;
        for t in &live.tracks {
            let (s, e) = (pos(t.start), pos(t.end));
            match t.status.as_str() {
                "waiting" => {}
                "reading" | "read errors" if first => {
                    if let Some(at) = live.at {
                        m.set(s..pos(at).clamp(s, e), Cell::Good);
                    }
                }
                _ => m.set(s..e, Cell::Good),
            }
        }
        for &l in &live.reread {
            m.set(pos(l)..pos(l) + 1, Cell::Recovered);
        }
        let failed = if self.busy() {
            Cell::Pending
        } else {
            Cell::Recovered
        };
        for &l in &live.failed {
            m.set(pos(l)..pos(l) + 1, failed);
        }
        for &(a, b) in &live.suspect {
            m.set(pos(a)..pos(b), Cell::Bad);
        }
        m.position = live.at.filter(|_| self.busy()).map(pos);
        Some(m)
    }

    /// The disc's figures.
    pub fn disc_stats(&self) -> Vec<(String, String, Tone)> {
        let Some(d) = &self.disc else {
            return Vec::new();
        };
        let audio: Vec<_> = d.tracks.iter().filter(|t| t.audio).collect();
        let n = |s: &str| s.to_owned();
        let mut v = vec![
            (
                n("TRACKS"),
                if audio.len() == d.tracks.len() {
                    audio.len().to_string()
                } else {
                    format!("{} + {} data", audio.len(), d.tracks.len() - audio.len())
                },
                Tone::Neutral,
            ),
            (
                n("LENGTH"),
                core::duration(audio.iter().map(|t| t.sectors()).sum()),
                Tone::Neutral,
            ),
            (
                n("C2 POINTERS"),
                n(if d.c2 { "yes" } else { "no" }),
                if d.c2 { Tone::Neutral } else { Tone::Warn },
            ),
            (
                n("READ OFFSET"),
                match self.offset() {
                    Ok(Offset::Database) => d
                        .db_offset
                        .as_ref()
                        .map_or("database".into(), |(o, _)| format!("{o:+} (database)")),
                    Ok(Offset::Manual(o)) => format!("{o:+} (entered)"),
                    Err(_) => n("unknown"),
                },
                if self.offset().is_ok() {
                    Tone::Neutral
                } else {
                    Tone::Warn
                },
            ),
        ];
        if d.htoa > 0 {
            v.push((n("HIDDEN TRACK"), core::duration(d.htoa), Tone::Neutral));
        }
        if let Some(m) = &d.mcn {
            v.push((n("CATALOGUE"), m.clone(), Tone::Neutral));
        }
        v.push((n("ACCURATERIP ID"), d.accuraterip_id.clone(), Tone::Neutral));
        v
    }

    /// Figures of the rip, live or finished.
    pub fn rip_stats(&self) -> Vec<(String, String, Tone)> {
        let n = |s: &str| s.to_owned();
        let tone = |bad: bool| if bad { Tone::Warn } else { Tone::Neutral };
        if let Some(r) = &self.ripped {
            let rd = &r.result["read"];
            let num = |k: &str| rd[k].as_u64().unwrap_or_default();
            let tracks = r.result["tracks"].as_array().map_or(0, Vec::len);
            let unconfirmed = r.result["tracks"]
                .as_array()
                .map_or(0, |v| v.iter().filter(|t| t["status"] != "ok").count());
            return vec![
                (
                    n("TRACKS OK"),
                    format!("{} of {tracks}", tracks - unconfirmed),
                    tone(unconfirmed > 0),
                ),
                (
                    n("C2 SECTORS"),
                    num("c2_sectors").to_string(),
                    tone(num("c2_sectors") > 0),
                ),
                (
                    n("TEST ≠ COPY"),
                    num("mismatched_sectors").to_string(),
                    tone(num("mismatched_sectors") > 0),
                ),
                (
                    n("SETTLED"),
                    num("settled_sectors").to_string(),
                    Tone::Neutral,
                ),
                (
                    n("FAILED"),
                    num("failed_sectors").to_string(),
                    tone(num("failed_sectors") > 0),
                ),
                (
                    n("RE-READ ROUNDS"),
                    num("rounds").to_string(),
                    Tone::Neutral,
                ),
                (
                    n("TIME"),
                    crate::human::duration(rd["seconds"].as_f64().unwrap_or_default()),
                    Tone::Neutral,
                ),
            ];
        }
        let Some(l) = &self.live else {
            return Vec::new();
        };
        let done = l
            .tracks
            .iter()
            .filter(|t| !matches!(t.status.as_str(), "waiting" | "reading"))
            .count();
        vec![
            (n("PASS"), self.pass.clone(), Tone::Neutral),
            (
                n("TRACKS"),
                format!("{done} of {} read", l.tracks.len()),
                Tone::Neutral,
            ),
            (
                n("READ ERRORS"),
                l.read_errors.to_string(),
                tone(l.read_errors > 0),
            ),
            (
                n("RE-READ"),
                plural(l.reread.len(), "sector", "sectors"),
                Tone::Neutral,
            ),
        ]
    }

    /// The positions that could not be confirmed, one line each.
    pub fn suspicious(&self) -> Vec<String> {
        let Some(r) = &self.ripped else {
            return Vec::new();
        };
        let mut v = Vec::new();
        for t in r.result["tracks"].as_array().into_iter().flatten() {
            for s in t["suspicious"].as_array().into_iter().flatten() {
                v.push(format!(
                    "Track {} · {} – {} · {} · {}",
                    t["number"].as_u64().unwrap_or_default(),
                    s["from"].as_str().unwrap_or("?"),
                    s["to"].as_str().unwrap_or("?"),
                    plural(
                        s["samples"].as_u64().unwrap_or_default() as usize,
                        "sample",
                        "samples"
                    ),
                    s["reason"].as_str().unwrap_or("uncertain"),
                ));
                if v.len() >= 200 {
                    return v;
                }
            }
        }
        v
    }

    /// The line under the page title and its tone.
    pub fn headline(&self) -> (String, Tone) {
        match self.phase {
            Phase::Ripping => (
                format!(
                    "{} · {}",
                    self.pass,
                    self.fraction
                        .map_or(String::new(), |f| format!("{:.0} %", f * 100.0))
                ),
                Tone::Accent,
            ),
            Phase::Stopping => ("Stopping the rip…".into(), Tone::Warn),
            Phase::Done | Phase::Problems => {
                let r = self.ripped.as_ref();
                (
                    r.map(|r| r.verdict.clone()).unwrap_or_default(),
                    if self.phase == Phase::Done {
                        Tone::Good
                    } else {
                        Tone::Warn
                    },
                )
            }
            Phase::Failed => (
                format!(
                    "The rip failed: {}",
                    self.error.as_deref().unwrap_or("unknown error")
                ),
                Tone::Bad,
            ),
            Phase::Idle => {
                if let Some(n) = &self.note {
                    return (n.clone(), Tone::Warn);
                }
                if self.reading {
                    return (
                        "Reading the table of contents and CD-TEXT…".into(),
                        Tone::Accent,
                    );
                }
                if let Some(e) = &self.disc_error {
                    return (e.clone(), Tone::Bad);
                }
                match &self.disc {
                    Some(d) => (core::disc_text(d), Tone::Neutral),
                    None if !self.loaded => ("Looking for drives…".into(), Tone::Unknown),
                    None if self.drives.is_empty() => (
                        "No optical drive found. Connect one and press Refresh (F5).".into(),
                        Tone::Unknown,
                    ),
                    None => (
                        "Insert an audio CD and press Read disc".into(),
                        Tone::Unknown,
                    ),
                }
            }
        }
    }

    /// The phase word for the badge.
    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        match self.phase {
            Phase::Idle => Status::idle(
                self.loaded && self.device().is_none(),
                self.blocker().is_none(),
            ),
            Phase::Ripping => Status::Working,
            Phase::Stopping => Status::Stopping,
            Phase::Done => Status::Complete,
            Phase::Problems => Status::Damaged,
            Phase::Failed => Status::Failed,
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        self.status().pair()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_appcore::audio::Track;
    use serde_json::json;

    fn device(n: &str) -> Device {
        Device {
            kind: Kind::Optical,
            node: n.into(),
            vendor: "DSTEST".into(),
            model: "Virtual".into(),
            ..Device::default()
        }
    }

    fn disc(db: bool) -> Disc {
        let track = |n: u8, s: i64, e: i64, audio: bool| Track {
            number: n,
            audio,
            start: s,
            end: e,
            pregap: 0,
            isrc: None,
            title: Some(format!("Song {n}")),
            performer: None,
            pre_emphasis: false,
        };
        Disc {
            drive: "DSTEST Virtual".into(),
            c2: true,
            tracks: vec![
                track(1, 0, 100, true),
                track(2, 100, 300, true),
                track(3, 300, 400, false),
            ],
            sessions: 1,
            mcn: None,
            title: Some("Album".into()),
            performer: Some("Band".into()),
            htoa: 0,
            accuraterip_id: "001-abc".into(),
            db_offset: db.then(|| (6, "DSTEST Virtual".into())),
            notes: Vec::new(),
        }
    }

    #[test]
    fn drives_disc_and_late_answers() {
        let mut a = Audio::new(true, Some("/rips".into()));
        assert_eq!(a.blocker().as_deref(), Some("Looking for drives…"));
        let mut disk = device("/dev/sdz");
        disk.kind = Kind::Disk;
        let read = a.set_drives(vec![device("/dev/sr1"), disk, device("/dev/sr2")]);
        assert_eq!(read.as_deref(), Some(Path::new("/dev/sr1")));
        assert_eq!(a.drives.len(), 2, "disks are not audio drives");
        assert!(a.reading);
        // Another drive is chosen before the first answers.
        assert_eq!(a.select(1).as_deref(), Some(Path::new("/dev/sr2")));
        assert!(!a.set_disc(Path::new("/dev/sr1"), Ok(disc(true))));
        assert!(a.set_disc(Path::new("/dev/sr2"), Ok(disc(false))));
        assert_eq!(a.name, "Band_-_Album");
        // No database offset: the toggle is off and the entered one is used.
        assert!(!a.use_db);
        a.use_db = true;
        assert!(a.blocker().unwrap().contains("no read offset"));
        a.use_db = false;
        a.set_manual(1_000_000);
        assert_eq!(a.manual, MAX_OFFSET);
        a.set_manual(667);
        let o = a.options().unwrap();
        assert_eq!(o.offset, Offset::Manual(667));
        assert_eq!(o.mode, "paranoid");
        assert!(!o.accuraterip && !o.names, "online lookups are opt-in");
        // The same list again does not read again.
        assert!(a
            .set_drives(vec![device("/dev/sr1"), device("/dev/sr2")])
            .is_none());
        let rows = a.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].title, "Song 1");
        assert_eq!(rows[0].artist, "Band");
        assert!(!rows[2].audio);
        assert!(rows[0].status.is_empty() && rows[0].progress < 0.0);
        a.set_name("  ");
        assert_eq!(a.blocker().as_deref(), Some("Enter a name for the rip"));
    }

    #[test]
    fn a_verdict_on_an_earlier_rip_outlives_drive_and_disc_changes() {
        let mut a = Audio::new(false, Some("/rips".into()));
        a.verifying = true;
        a.set_verified(Ok((true, "8 of 8 tracks match".into())));
        // The drive list (it arrives late after opening the page), another
        // drive, the disc read again: the verdict stays.
        a.set_drives(vec![device("/dev/sr1"), device("/dev/sr2")]);
        a.select(1);
        a.set_disc(Path::new("/dev/sr2"), Ok(disc(true)));
        a.again();
        assert_eq!(a.verified, Some((true, "8 of 8 tracks match".into())));
        // A new rip replaces it.
        a.set_disc(Path::new("/dev/sr2"), Ok(disc(true)));
        a.start().unwrap();
        assert_eq!(a.verified, None);
    }

    #[test]
    fn a_rip_live_then_finished_with_problems() {
        let mut a = Audio::new(false, Some("/rips".into()));
        a.set_drives(vec![device("/dev/sr1")]);
        a.set_disc(Path::new("/dev/sr1"), Ok(disc(true)));
        let (o, d) = a.start().unwrap();
        assert_eq!(o.offset, Offset::Database);
        assert!(a.busy() && a.start().is_none());
        assert!(a.select(0).is_none() && a.again().is_none());
        let mut l = Live::new(&d);
        let ev = |kind: &str, pass: &str, lba: i64| {
            json!({"type": "event", "event": {"kind": kind, "pass": pass, "lba": lba,
                "done": lba, "total": 300}})
        };
        l.apply(&ev("pass-start", "test", 0));
        l.apply(&ev("progress", "test", 150));
        l.apply(&ev("read-failed", "test", 120));
        a.set_live(l.clone());
        a.set_progress(Some(0.5), "Test read");
        let rows = a.rows();
        assert_eq!(rows[0].status, "tested");
        assert_eq!(rows[1].status, "read errors");
        assert!((rows[1].progress - 0.25).abs() < 0.01);
        let m = a.map().unwrap();
        assert_eq!(m.get(10), Some(Cell::Good));
        assert_eq!(m.get(120), Some(Cell::Pending));
        assert_eq!(m.get(200), Some(Cell::Untried));
        assert_eq!(m.position, Some(150));
        assert!(a.headline().0.starts_with("Test read · 50"));
        // The result: track 2 could not be confirmed.
        let result = json!({"status": "suspicious", "read": {"c2_sectors": 3, "rounds": 2,
            "suspects": [{"start": 588 * 120, "end": 588 * 121, "reason": "no agreement"}]},
            "tracks": [
              {"number": 1, "test_crc": "AAAA0001", "copy_crc": "AAAA0001", "status": "ok",
               "suspicious": []},
              {"number": 2, "test_crc": "BBBB0002", "copy_crc": "CCCC0003",
               "status": "suspicious", "suspicious": [
                 {"from": "0:00.266", "to": "0:00.280", "samples": 588,
                  "reason": "no agreement"}]}]});
        l.finish(&result);
        a.finish(Ok(Ripped {
            ok: true,
            verdict: core::rip_verdict(&result),
            dir: "/rips/Band_-_Album".into(),
            live: l,
            result,
        }));
        assert_eq!(a.phase, Phase::Problems);
        let rows = a.rows();
        assert_eq!(rows[0].crc, "AAAA0001 (test = copy)");
        assert_eq!(rows[0].tone, Tone::Good);
        assert_eq!(rows[1].crc, "test BBBB0002 ≠ copy CCCC0003");
        assert_eq!(rows[1].tone, Tone::Bad);
        assert!(rows[1].note.contains("no agreement"));
        assert_eq!(a.suspicious().len(), 1);
        let m = a.map().unwrap();
        assert_eq!(m.get(120), Some(Cell::Bad));
        assert_eq!(m.position, None);
        assert_eq!(
            a.report().unwrap(),
            Path::new("/rips/Band_-_Album/Band_-_Album.json")
        );
        assert!(a
            .rip_stats()
            .iter()
            .any(|s| s.0 == "C2 SECTORS" && s.1 == "3"));
    }

    #[test]
    fn stop_and_failure() {
        let mut a = Audio::new(true, Some("/rips".into()));
        a.set_drives(vec![device("/dev/sr1")]);
        a.set_disc(Path::new("/dev/sr1"), Ok(disc(true)));
        a.start().unwrap();
        assert!(a.stop());
        assert!(!a.stop());
        a.finish(Err("Cancelled; nothing was kept".into()));
        assert_eq!(a.phase, Phase::Idle);
        assert_eq!(a.headline().1, Tone::Warn);
        assert!(a.map().is_none());
        a.start().unwrap();
        a.finish(Err("the drive went away".into()));
        assert_eq!(a.phase, Phase::Failed);
        assert!(a.headline().0.contains("went away"));
        // A finished job ignores late progress.
        a.set_progress(Some(0.9), "x");
        assert_eq!(a.fraction, None);
        assert!(a.again().is_some());
        assert_eq!(a.phase, Phase::Idle);
    }

    #[test]
    fn names_replace_cd_text_when_asked() {
        let mut a = Audio::new(true, Some("/rips".into()));
        a.set_drives(vec![device("/dev/sr1")]);
        a.set_disc(Path::new("/dev/sr1"), Ok(disc(true)));
        assert!(a.ask_names().is_none(), "off until the user turns it on");
        a.musicbrainz = true;
        assert!(a.ask_names().is_some());
        assert!(a.ask_names().is_none());
        let f = Found {
            status: "named".into(),
            album: "Real Album".into(),
            artist: "Real Band".into(),
            tracks: vec![(1, "Real Song".into(), "Real Band".into())],
            ..Found::default()
        };
        assert!(a.set_names(Path::new("/dev/sr1"), Ok(f)));
        assert_eq!(a.rows()[0].title, "Real Song");
        assert_eq!(a.rows()[1].title, "Song 2");
        assert_eq!(a.album().0, "Real Album");
        assert_eq!(a.name, "Real_Band_-_Real_Album");
    }

    #[test]
    fn a_chooser_for_several_matches() {
        use crate::backend::demo_audio::{demo_found_many, demo_found_release};
        let mut a = Audio::new(true, Some("/rips".into()));
        a.set_drives(vec![device("/dev/sr1")]);
        a.set_disc(Path::new("/dev/sr1"), Ok(disc(true)));
        let cd_text_name = a.name.clone();
        a.musicbrainz = true;
        a.ask_names().unwrap();
        assert!(a.ask_release(0).is_none(), "nothing to choose yet");
        a.set_names(Path::new("/dev/sr1"), Ok(demo_found_many()));
        assert_eq!(a.candidates.len(), 3);
        assert_eq!(a.name, cd_text_name, "CD-TEXT names stay until a choice");
        assert!(a.names_text().contains("3 releases"), "{}", a.names_text());
        let (node, n) = a.ask_release(1).unwrap();
        assert_eq!((node.to_str().unwrap(), n.as_str()), ("/dev/sr1", "2"));
        assert!(a.ask_release(0).is_none(), "one lookup at a time");
        a.set_names(Path::new("/dev/sr1"), demo_found_release(&n));
        assert_eq!(a.album().0, "Demo Album");
        assert_eq!(a.name, "The_Demo_Band_-_Demo_Album");
        assert_eq!(a.candidates.len(), 3, "the other matches stay offered");
        assert!(a.names_text().contains("one of 3 matches"));
        // Another choice; a name the user typed stays.
        a.set_name("my rip");
        a.ask_release(0).unwrap();
        a.set_names(Path::new("/dev/sr1"), demo_found_release("1"));
        assert_eq!(a.album().0, "Demo Album (Remastered)");
        assert_eq!(a.name, "my rip");
    }
}
