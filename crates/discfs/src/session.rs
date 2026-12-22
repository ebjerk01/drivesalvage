// SPDX-License-Identifier: GPL-3.0-or-later
//! Sessions of a multi-session disc: each session's ISO 9660 volume
//! descriptor set and file tree, and the files that only older sessions list
//! (deleted or replaced by a later session, but still on the disc).
//!
//! # Provenance
//!
//! Original code from ECMA-119 4th edition: 6.2.1 (the volume descriptor set
//! starts at logical sector 16 of the volume), 8.4 (primary volume descriptor:
//! volume space size at BP 81, root directory record at BP 157) and 9.1
//! (directory records hold absolute logical block numbers). A CD written in
//! several sessions records a new volume descriptor set 16 sectors after the
//! first track of each session (the convention of multi-session recording
//! described in the Orange Book / ECMA-394 summaries and observed on our own
//! discs and on images made with `xorriso -as mkisofs -C -M`); a later set's
//! directories can point into earlier sessions, so files that a later session
//! no longer lists remain readable through the earlier set.
//!
//! The session layout comes from the disc's TOC (a cue sheet, CloneCD file
//! or `.dsr` project, passed in as [`SessionSpec`]s) or, without one, from
//! [`scan`], which looks for volume descriptor sets whose primary descriptor
//! is plausible for a session start (see there).

use std::collections::HashMap;
use std::io::{Read, Seek};

use serde::Serialize;

use crate::bytes::{both32, slice, u8_at};
use crate::image::{DiscImage, SECTOR};
use crate::iso9660::{self, IsoInfo, VD_START};
use crate::report::{self, Entry, EntryKind, ExtentKind, Issue, Severity, Source, Summary};

/// Where a session starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SessionSpec {
    /// Session number, from 1.
    pub number: u32,
    /// First sector of the session's first track; its volume descriptors
    /// start 16 sectors later.
    pub start: u64,
    /// One past its last sector (the lead-out), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<u64>,
}

/// The end of the first session as its primary descriptor records it.
pub fn first_session_end<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<u64> {
    let b = pvd_of(img, VD_START)?;
    both32(&b, 80).map(|v| session_end(0, u64::from(v)))
}

/// Most sessions handled (a CD holds at most 99 tracks).
const MAX_SESSIONS: usize = 99;

/// Find volume descriptor sets by scanning every rescued sector for a primary
/// volume descriptor (ECMA-119 8.4) that starts a session: the one at sector
/// 16, and any later one whose root directory lies at or after it and inside
/// its volume space. That rule rejects the descriptors of an ISO image stored
/// as a file on the disc, whose locations are relative to the file and so
/// point before the descriptor. `progress(done, total)` returning `true`
/// stops the scan.
pub fn scan<R: Read + Seek>(
    img: &mut DiscImage<R>,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Vec<SessionSpec> {
    scan_from(img, 0, progress)
}

/// [`scan`] for sessions after the first one only, from sector `from` on (the
/// first session's end, so a single-session image costs nothing to check).
/// The first session (at sector 0) is always included when it is plausible.
pub fn scan_from<R: Read + Seek>(
    img: &mut DiscImage<R>,
    from: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Vec<SessionSpec> {
    let n = img.sectors();
    let mut starts = Vec::new();
    if from > VD_START && plausible_set(img, VD_START) {
        starts.push(0);
    }
    let mut prev_cd001 = false;
    for s in from.max(VD_START)..n {
        if s % 8192 == 0 && progress(s, n) {
            break;
        }
        let Ok(h) = img.read_meta(s * SECTOR, 8) else {
            prev_cd001 = false;
            continue;
        };
        let is_vd = slice(&h, 1, 5) == Some(b"CD001");
        // Only the first descriptor of a set (the previous sector is not one).
        if is_vd && !prev_cd001 && plausible_set(img, s) {
            starts.push(s - VD_START);
            if starts.len() >= MAX_SESSIONS {
                break;
            }
        }
        prev_cd001 = is_vd;
    }
    let mut out: Vec<SessionSpec> = starts
        .iter()
        .enumerate()
        .map(|(i, &start)| SessionSpec {
            number: i as u32 + 1,
            start,
            end: None,
        })
        .collect();
    // A session ends where its volume space ends (8.4.8 counts from sector 0).
    for sp in out.iter_mut() {
        if let Some(b) = pvd_of(img, sp.start + VD_START) {
            sp.end = both32(&b, 80).map(|v| session_end(sp.start, u64::from(v)));
        }
    }
    out
}

/// One past the last sector of a session starting at `start` whose primary
/// descriptor records a volume space size of `space` blocks. ECMA-119 8.4.8
/// counts the whole volume from sector 0, and some writers record that; others
/// (xorriso, observed 2026-12-22) record only the session's own blocks.
fn session_end(start: u64, space: u64) -> u64 {
    if space > start + VD_START {
        space
    } else {
        start.saturating_add(space)
    }
}

/// The primary volume descriptor of the set at `vd`.
fn pvd_of<R: Read + Seek>(img: &mut DiscImage<R>, vd: u64) -> Option<Vec<u8>> {
    for s in vd..vd.saturating_add(16) {
        let b = img.read_sectors(s, 1).ok()?;
        if slice(&b, 1, 5) != Some(b"CD001") {
            return None;
        }
        match u8_at(&b, 0)? {
            1 => return Some(b),
            255 => return None,
            _ => {}
        }
    }
    None
}

fn plausible_set<R: Read + Seek>(img: &mut DiscImage<R>, vd: u64) -> bool {
    let Some(b) = pvd_of(img, vd) else {
        return false;
    };
    if vd == VD_START {
        return true;
    }
    let (Some(space), Some(root)) = (both32(&b, 80), both32(&b, 156 + 2)) else {
        return false;
    };
    let (space, root) = (u64::from(space), u64::from(root));
    let end = session_end(vd - VD_START, space);
    if !(root >= vd && root < end && end <= img.sectors().saturating_add(1 << 20)) {
        return false;
    }
    // ECMA-119 6.8.2.2: the root directory starts with its own record, which
    // points back at it. Locations relative to an image stored as a file do
    // not land on such a record.
    img.read_sectors(root, 1)
        .ok()
        .and_then(|b| iso9660::parse_record(&b))
        .is_some_and(|r| r.name == [0] && u64::from(r.location) + u64::from(r.xar_len) == root)
}

/// One session as read.
#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    /// Where it is.
    #[serde(flatten)]
    pub spec: SessionSpec,
    /// Sector of its first volume descriptor.
    pub vds_sector: u64,
    /// Its ISO 9660 descriptors, when readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iso9660: Option<IsoInfo>,
    /// The view listed (Rock Ridge, Joliet or plain).
    pub listing: Option<Source>,
    /// Totals of its listing.
    pub summary: Summary,
    /// Its files and directories.
    pub entries: Vec<Entry>,
    /// Problems in its structures.
    pub issues: Vec<Issue>,
}

/// Why a file of an older session is not in the last one as it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// The last session does not list the path.
    Deleted,
    /// The last session lists the path with other data.
    Replaced,
}

/// A file only an older session holds.
#[derive(Debug, Clone, Serialize)]
pub struct OlderFile {
    /// The newest session that lists this version.
    pub session: u32,
    /// What happened to it later.
    pub change: Change,
    /// The file, as that session lists it.
    pub entry: Entry,
}

/// Every session and the files only older sessions hold.
#[derive(Debug, Clone, Serialize)]
pub struct SessionsReport {
    /// Where the session layout came from: `layout` (TOC, cue, CCD, .dsr) or
    /// `scan`.
    pub layout_source: String,
    /// The sessions, oldest first.
    pub sessions: Vec<SessionView>,
    /// Older versions and deleted files, by path.
    pub older_files: Vec<OlderFile>,
    /// Problems.
    pub issues: Vec<Issue>,
}

impl SessionsReport {
    /// The session numbered `n`.
    pub fn get(&self, n: u32) -> Option<&SessionView> {
        self.sessions.iter().find(|s| s.spec.number == n)
    }
}

/// A file's data runs: (file offset, disc offset, length).
type DataKey = Vec<(u64, Option<u64>, u64)>;

/// Data runs of a file, to compare versions.
fn data_key(e: &Entry) -> DataKey {
    e.extents
        .iter()
        .filter(|x| x.kind != ExtentKind::Sparse)
        .map(|x| (x.file_offset, x.disc_offset, x.length))
        .collect()
}

/// Read one session's ISO 9660 tree.
pub fn read_session<R: Read + Seek>(img: &mut DiscImage<R>, spec: SessionSpec) -> SessionView {
    let vds = spec.start.saturating_add(VD_START);
    let mut v = SessionView {
        spec,
        vds_sector: vds,
        iso9660: None,
        listing: None,
        summary: Summary::default(),
        entries: Vec::new(),
        issues: Vec::new(),
    };
    match iso9660::read_at(img, vds) {
        Some(iso) => {
            if let Some((s, t)) = iso.best() {
                v.listing = Some(s);
                v.entries = t.clone();
            }
            v.issues = iso.issues;
            v.iso9660 = Some(iso.info);
        }
        None => v.issues.push(Issue::new(
            Severity::Error,
            "session",
            Some(vds),
            format!("session {}: no ISO 9660 volume descriptor set", spec.number),
        )),
    }
    for e in v.entries.iter_mut() {
        report::assess(e, img);
    }
    v.summary = Summary::of(&v.entries);
    v
}

/// Read every session and compare each older session with the last one.
pub fn analyze_sessions<R: Read + Seek>(
    img: &mut DiscImage<R>,
    specs: &[SessionSpec],
    layout_source: &str,
) -> SessionsReport {
    let mut r = SessionsReport {
        layout_source: layout_source.to_string(),
        sessions: specs
            .iter()
            .take(MAX_SESSIONS)
            .map(|&s| read_session(img, s))
            .collect(),
        older_files: Vec::new(),
        issues: Vec::new(),
    };
    if r.sessions.is_empty() {
        r.issues.push(Issue::new(
            Severity::Error,
            "session",
            None,
            "no ISO 9660 session found",
        ));
        return r;
    }
    // Paths of the newest session with a listing.
    let Some(last) = r.sessions.iter().rposition(|s| s.listing.is_some()) else {
        return r;
    };
    let newest: HashMap<&str, &Entry> = r.sessions[last]
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| (e.path.as_str(), e))
        .collect();
    // Each version once, credited to the newest older session listing it.
    let mut seen: HashMap<(String, DataKey), usize> = HashMap::new();
    let mut older = Vec::new();
    for s in r.sessions[..last].iter().rev() {
        for e in s.entries.iter().filter(|e| e.kind == EntryKind::File) {
            let key = data_key(e);
            let change = match newest.get(e.path.as_str()) {
                None => Change::Deleted,
                Some(n) if data_key(n) != key || n.size != e.size => Change::Replaced,
                Some(_) => continue,
            };
            if seen.contains_key(&(e.path.clone(), key.clone())) {
                continue;
            }
            seen.insert((e.path.clone(), key), older.len());
            let mut entry = e.clone();
            entry.notes.push(format!(
                "session {}: {}",
                s.spec.number,
                match change {
                    Change::Deleted => "not listed by the last session (deleted later)",
                    Change::Replaced => "older version; the last session lists other data",
                }
            ));
            older.push(OlderFile {
                session: s.spec.number,
                change,
                entry,
            });
        }
    }
    older.sort_by(|a, b| {
        a.entry
            .path
            .cmp(&b.entry.path)
            .then(b.session.cmp(&a.session))
    });
    r.older_files = older;
    for s in &r.sessions {
        if s.listing.is_none() {
            r.issues.push(Issue::new(
                Severity::Warning,
                "session",
                Some(s.vds_sector),
                format!("session {}: no readable file tree", s.spec.number),
            ));
        }
    }
    r
}
