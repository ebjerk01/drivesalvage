// SPDX-License-Identifier: GPL-3.0-or-later
//! The catalogue's data: a disc's record (kept in its folder), its catalogue
//! entry (record plus file list and thumbnails) and the index rows.
//!
//! Provenance: original code.

use serde::{Deserialize, Serialize};

use crate::fingerprint::{Fingerprint, TocTrack, Volume};

/// Name of the record file in each disc folder.
pub const RECORD_FILE: &str = "archive-disc.json";
/// Format number of the record and catalogue files.
pub const FORMAT: u32 = 1;

/// Where a disc stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// Every sector read (or every file intact): nothing more to do.
    Complete,
    /// Read to the end, but unreadable sectors remain: on the retry list.
    Damaged,
    /// The read stopped (time budget, Ctrl-C, a failure) before it finished:
    /// on the retry list; the project resumes.
    Interrupted,
}

impl State {
    /// Whether the disc is on the "needs another pass" list.
    pub fn needs_pass(self) -> bool {
        self != State::Complete
    }

    pub fn name(self) -> &'static str {
        match self {
            State::Complete => "complete",
            State::Damaged => "damaged",
            State::Interrupted => "interrupted",
        }
    }

    /// In plain words, for lists.
    pub fn describe(self) -> &'static str {
        match self {
            State::Complete => "complete",
            State::Damaged => "damaged: needs another pass",
            State::Interrupted => "not finished: needs another pass",
        }
    }
}

/// What could not be read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Damage {
    pub unreadable_sectors: u64,
    pub damaged_files: u64,
    pub missing_bytes: u64,
    pub unknown_files: u64,
    pub lost_areas: u64,
}

impl Damage {
    pub fn is_none(&self) -> bool {
        *self == Damage::default()
    }
}

/// One session's readable range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub number: u8,
    pub start: i64,
    pub end: i64,
}

/// A disc's record: identity, state and the user's notes. Kept in the disc
/// folder as `archive-disc.json`; the catalogue is derived from it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscRecord {
    pub format: u32,
    /// Catalogue id: the fingerprint stem, `-2`, `-3`... for further copies.
    pub id: String,
    pub fingerprint: Fingerprint,
    /// The disc's name: its volume label, else a generated one.
    pub label: String,
    /// A title the user gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// `cd`, `dvd` or `bd`.
    pub medium: String,
    /// The drive's current profile name (CD-R, DVD+RW, BD-ROM, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// `data`, `audio` or `mixed`.
    pub content: String,
    pub sectors: u64,
    pub sector_size: u32,
    /// Bytes of disc data (sectors times 2048, or 2352 for audio).
    pub size_bytes: u64,
    #[serde(default)]
    pub sessions: Vec<Session>,
    #[serde(default)]
    pub tracks: Vec<TocTrack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<Volume>,
    /// First archived (RFC 3339).
    pub archived: String,
    /// Last read or changed.
    pub updated: String,
    /// Every drive that read it.
    #[serde(default)]
    pub drives: Vec<String>,
    pub state: State,
    /// The backup's result in plain words.
    pub verdict: String,
    #[serde(default)]
    pub damage: Damage,
    /// Read runs so far.
    #[serde(default)]
    pub runs: u32,
    /// Seconds spent reading, all runs.
    #[serde(default)]
    pub read_seconds: f64,
    /// Another copy of this disc that was archived first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_of: Option<String>,
    /// The current export, relative to the disc folder (`.` or
    /// `export-<stamp>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export: Option<String>,
    /// The image file in the export (`Label.cue`, `Label.iso`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// SHA-256 of the image's data file (the BIN, IMG or ISO).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_sha256: Option<String>,
    /// The copy-protection check at intake (absent in records made before
    /// the check existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protection: Option<Protection>,
}

/// What the copy-protection check at intake found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProtectionStatus {
    /// The drive or the file system says the disc uses a copy-protection
    /// system (CSS, CPRM, AACS, ...).
    Protected,
    /// The check ran and found none.
    NotProtected,
    /// The check could not tell (the drive refused, the file system was
    /// unreadable, ...). Never blocks a batch.
    Unknown,
}

impl ProtectionStatus {
    pub fn name(self) -> &'static str {
        match self {
            ProtectionStatus::Protected => "protected",
            ProtectionStatus::NotProtected => "not-protected",
            ProtectionStatus::Unknown => "unknown",
        }
    }

    /// In plain words.
    pub fn describe(self) -> &'static str {
        match self {
            ProtectionStatus::Protected => "copy-protected",
            ProtectionStatus::NotProtected => "not copy-protected",
            ProtectionStatus::Unknown => "copy protection unknown",
        }
    }
}

/// The result of the copy-protection check of a disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Protection {
    pub status: ProtectionStatus,
    /// The system named by the drive or file system (`CSS/CPPM`, `CPRM`,
    /// `AACS`), when protected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// How it was found, in plain words ("READ DISC STRUCTURE copyright
    /// information: CPST 01h", "an AACS folder in the UDF file system", ...).
    pub how: String,
}

impl Protection {
    /// One line for lists: "copy-protected (CSS/CPPM)".
    pub fn line(&self) -> String {
        match &self.system {
            Some(s) => format!("{} ({s})", self.status.describe()),
            None => self.status.describe().to_owned(),
        }
    }
}

/// What a file is, from its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Photo,
    Video,
    Audio,
    Document,
    Other,
}

impl Kind {
    pub const ALL: [Kind; 5] = [
        Kind::Photo,
        Kind::Video,
        Kind::Audio,
        Kind::Document,
        Kind::Other,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Photo => "photo",
            Kind::Video => "video",
            Kind::Audio => "audio",
            Kind::Document => "document",
            Kind::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL
            .into_iter()
            .find(|k| k.name() == s || format!("{}s", k.name()) == s)
    }

    /// From the file name's extension (an ISO 9660 `;1` version is ignored).
    pub fn of(path: &str) -> Kind {
        let name = path.rsplit('/').next().unwrap_or(path);
        let name = name.split(';').next().unwrap_or(name);
        let ext = match name.rsplit_once('.') {
            Some((_, e)) => e.to_ascii_lowercase(),
            None => return Kind::Other,
        };
        match ext.as_str() {
            "jpg" | "jpeg" | "jpe" | "png" | "gif" | "bmp" | "tif" | "tiff" | "heic" | "heif"
            | "webp" | "cr2" | "crw" | "nef" | "dng" | "orf" | "arw" | "raf" | "pcd" => Kind::Photo,
            "mpg" | "mpeg" | "mp4" | "m4v" | "avi" | "mov" | "mts" | "m2ts" | "vob" | "wmv"
            | "3gp" | "mkv" | "dv" | "flv" | "dat" | "mod" | "tod" => Kind::Video,
            "mp3" | "wav" | "flac" | "ogg" | "oga" | "m4a" | "wma" | "aac" | "aif" | "aiff"
            | "mid" | "midi" | "opus" => Kind::Audio,
            "pdf" | "doc" | "docx" | "txt" | "rtf" | "odt" | "ods" | "odp" | "xls" | "xlsx"
            | "ppt" | "pptx" | "htm" | "html" | "wpd" | "wps" | "csv" => Kind::Document,
            _ => Kind::Other,
        }
    }
}

/// One file on a disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRow {
    /// Path on the disc (`/DCIM/IMG_0001.JPG`).
    pub path: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<String>,
    /// SHA-256 of the extracted copy (intact files only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// `intact`, `damaged`, `unknown` (the file report's status).
    pub status: String,
    pub kind: Kind,
    /// The extracted copy, relative to the disc folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<String>,
}

/// A photo thumbnail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thumb {
    /// Path of the photo on the disc.
    pub file: String,
    /// The PNG, relative to the catalogue folder.
    pub image: String,
}

/// An audio track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrack {
    pub number: u8,
    pub start: i64,
    pub sectors: u64,
}

/// A catalogue entry: the record plus what was found on the disc.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(flatten)]
    pub record: DiscRecord,
    /// The disc folder, relative to the library.
    pub folder: String,
    pub file_count: u64,
    pub total_bytes: u64,
    /// Files by kind.
    #[serde(default)]
    pub kinds: std::collections::BTreeMap<Kind, u64>,
    /// Oldest and newest file date (`YYYY-MM-DD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_date: Option<String>,
    #[serde(default)]
    pub files: Vec<FileRow>,
    #[serde(default)]
    pub audio_tracks: Vec<AudioTrack>,
    #[serde(default)]
    pub thumbnails: Vec<Thumb>,
}

impl Entry {
    /// The name to show: the user's title, else the label.
    pub fn name(&self) -> &str {
        self.record.title.as_deref().unwrap_or(&self.record.label)
    }
}

/// One row of `index.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexRow {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub medium: String,
    pub content: String,
    pub archived: String,
    pub state: State,
    pub verdict: String,
    pub file_count: u64,
    pub total_bytes: u64,
    pub folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_date: Option<String>,
    #[serde(default)]
    pub kinds: std::collections::BTreeMap<Kind, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail: Option<String>,
}

impl From<&Entry> for IndexRow {
    fn from(e: &Entry) -> IndexRow {
        let r = &e.record;
        IndexRow {
            id: r.id.clone(),
            label: r.label.clone(),
            title: r.title.clone(),
            medium: r.medium.clone(),
            content: r.content.clone(),
            archived: r.archived.clone(),
            state: r.state,
            verdict: r.verdict.clone(),
            file_count: e.file_count,
            total_bytes: e.total_bytes,
            folder: e.folder.clone(),
            volume_id: r.volume.as_ref().map(|v| v.id.clone()),
            first_date: e.first_date.clone(),
            last_date: e.last_date.clone(),
            kinds: e.kinds.clone(),
            copy_of: r.copy_of.clone(),
            thumbnail: e.thumbnails.first().map(|t| t.image.clone()),
        }
    }
}

/// `index.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Index {
    pub format: u32,
    pub discs: Vec<IndexRow>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_from_names() {
        assert_eq!(Kind::of("/DCIM/IMG_0001.JPG;1"), Kind::Photo);
        assert_eq!(Kind::of("/MPEGAV/AVSEQ01.DAT"), Kind::Video);
        assert_eq!(Kind::of("/a/song.Mp3"), Kind::Audio);
        assert_eq!(Kind::of("/letter.pdf"), Kind::Document);
        assert_eq!(Kind::of("/README"), Kind::Other);
        assert_eq!(Kind::parse("photos"), Some(Kind::Photo));
        assert_eq!(Kind::parse("x"), None);
        assert!(State::Damaged.needs_pass() && !State::Complete.needs_pass());
    }
}
