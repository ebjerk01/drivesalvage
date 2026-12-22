// SPDX-License-Identifier: GPL-3.0-or-later
//! What is on an audio CD: the TOC, sessions, track flags, CD-TEXT, the media
//! catalog number, ISRCs, pregaps (index 00) and hidden track one audio, and
//! the AccurateRip disc identifiers. Everything is read with allow-listed,
//! read-only MMC commands.
//!
//! Provenance: MMC-6 6.25 READ TOC/PMA/ATIP formats 0000b, 0010b and 0101b,
//! MMC-6 6.5 GET CONFIGURATION (feature 001Eh CD Read), MMC-3 r10g 6.3.11 mode
//! page 2Ah, MMC-3 r10g 5.22 READ SUB-CHANNEL (formats 02h and 03h), MMC-6 6.19
//! READ CD with formatted Q (Table 357); the Q modes of ECMA-130 22.3 through
//! `drivesalvage_formats::qcode`. Original code.

use serde::Serialize;

use drivesalvage_core::mmc::{
    parse_capabilities_page, parse_configuration, parse_inquiry, parse_mode_sense10, parse_raw_toc,
    parse_toc,
};
use drivesalvage_formats::cdtext::{self, CdTextData};
use drivesalvage_formats::qcode::{self, QFrame};
use drivesalvage_transport::mmc::{
    C2Field, MainChannel, MmcCommand, PageControl, ReadCdRequest, SectorType, Subchannel,
    KEY_UNIT_ATTENTION,
};
use drivesalvage_transport::{Transport, TransportError};

use crate::accuraterip::DiscId;

/// Sectors between a session's lead-out and the next session's first track.
pub const SESSION_GAP: i64 = 11_400;

/// The drive, as far as ripping cares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct DriveInfo {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    /// READ CD returns C2 error pointers (feature 001Eh or page 2Ah).
    pub c2: bool,
    /// Page 2Ah says the CD-DA stream is accurate (no jitter between reads).
    pub accurate_stream: Option<bool>,
}

impl DriveInfo {
    pub fn name(&self) -> String {
        format!("{} {} {}", self.vendor, self.product, self.revision)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// One TOC track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TrackInfo {
    pub number: u8,
    pub session: u8,
    pub audio: bool,
    /// LBA of index 01 (the TOC address).
    pub start: i64,
    /// One past the last LBA, by the TOC: the next track's start, or the
    /// session's lead-out.
    pub end: i64,
    /// LBA where index 00 begins when the track has a pregap (found in the Q
    /// sub-channel); `None` when there is none or it is unknown.
    pub pregap_start: Option<i64>,
    /// Indexes 02 and up: `(number, LBA)`, from the Q sub-channel of a rip.
    pub indexes: Vec<(u8, i64)>,
    pub pre_emphasis: bool,
    pub copy_permitted: bool,
    pub four_channel: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub songwriter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
}

impl TrackInfo {
    /// Sectors by the TOC.
    pub fn sectors(&self) -> i64 {
        (self.end - self.start).max(0)
    }

    /// Pregap sectors (index 00), 0 when none is known.
    pub fn pregap(&self) -> i64 {
        self.pregap_start.map_or(0, |p| (self.start - p).max(0))
    }
}

/// Everything known about the disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscInfo {
    pub tracks: Vec<TrackInfo>,
    /// Lead-out of the last session.
    pub leadout: i64,
    /// Sessions on the disc.
    pub sessions: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performer: Option<String>,
    /// CD-TEXT as decoded (all blocks), if the disc has any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdtext: Option<CdTextData>,
    /// Hidden track one audio: the sectors before track 1's index 01, when
    /// track 1 is audio and starts after LBA 0.
    pub htoa_sectors: i64,
    pub accuraterip: DiscId,
    /// Notes about what could not be read.
    pub notes: Vec<String>,
}

impl DiscInfo {
    /// The audio tracks.
    pub fn audio(&self) -> impl Iterator<Item = &TrackInfo> {
        self.tracks.iter().filter(|t| t.audio)
    }

    /// The track with this number.
    pub fn track(&self, n: u8) -> Option<&TrackInfo> {
        self.tracks.iter().find(|t| t.number == n)
    }

    /// Whether a data track exists (mixed-mode or Enhanced CD).
    pub fn has_data(&self) -> bool {
        self.tracks.iter().any(|t| !t.audio)
    }

    /// Position (0-based) of track `n` in the AccurateRip track list (the TOC).
    pub fn ar_index(&self, n: u8) -> Option<usize> {
        self.tracks.iter().position(|t| t.number == n)
    }
}

fn ua_retry<R>(mut f: impl FnMut() -> Result<R, TransportError>) -> Result<R, TransportError> {
    match f() {
        Err(TransportError::Sense { key, .. }) if key == KEY_UNIT_ATTENTION => f(),
        r => r,
    }
}

fn fetch<T: Transport + ?Sized>(
    dev: &mut T,
    cmd: MmcCommand,
    len: usize,
) -> Result<Vec<u8>, TransportError> {
    let mut buf = vec![0u8; len];
    let o = ua_retry(|| dev.mmc_in(&cmd, &mut buf))?;
    buf.truncate(o.transferred);
    Ok(buf)
}

/// Identifies the drive: INQUIRY, the CD Read feature and page 2Ah.
pub fn drive_info<T: Transport + ?Sized>(dev: &mut T) -> Result<DriveInfo, String> {
    let inq = fetch(dev, MmcCommand::inquiry(96), 96).map_err(|e| format!("INQUIRY: {e}"))?;
    let inq = parse_inquiry(&inq).map_err(|e| format!("INQUIRY: {e}"))?;
    if inq.device_type != 0x05 {
        return Err(format!(
            "device type {:02x}h is not a CD/DVD drive",
            inq.device_type
        ));
    }
    let mut d = DriveInfo {
        vendor: inq.vendor.trim().to_string(),
        product: inq.product.trim().to_string(),
        revision: inq.revision.trim().to_string(),
        ..DriveInfo::default()
    };
    if let Ok(b) = fetch(dev, MmcCommand::get_configuration(2, 0x001E, 16), 16) {
        if let Ok(c) = parse_configuration(&b) {
            d.c2 |= c.cd_read.is_some_and(|r| r.c2_flags);
        }
    }
    if let Ok(b) = fetch(
        dev,
        MmcCommand::mode_sense10(PageControl::Current, 0x2A, 256),
        256,
    ) {
        if let Ok(pages) = parse_mode_sense10(&b) {
            if let Some(p) = pages.iter().find(|p| p.code == 0x2A) {
                if let Ok(c) = parse_capabilities_page(&p.bytes) {
                    d.c2 |= c.c2_pointers;
                    d.accurate_stream = Some(c.cdda_accurate);
                }
            }
        }
    }
    Ok(d)
}

/// A read of one sector's formatted Q (with the main channel, which drives
/// handle best). `None` when the read fails or the frame is not valid.
pub fn read_q<T: Transport + ?Sized>(dev: &mut T, lba: i64) -> Option<QFrame> {
    let req = ReadCdRequest {
        sector_type: SectorType::Any,
        main: MainChannel::Raw,
        c2: C2Field::None,
        sub: Subchannel::Q,
    };
    let mut buf = vec![0u8; 2352 + 16];
    let cmd = MmcCommand::read_cd(i32::try_from(lba).ok()?, 1, req);
    ua_retry(|| dev.mmc_in(&cmd, &mut buf)).ok()?;
    let mut q = [0u8; 12];
    q.copy_from_slice(&buf[2352..2364]);
    qcode::decode(&q).or_else(|| {
        // Some drives return the frame with a zero CRC.
        (q[10] == 0 && q[11] == 0)
            .then(|| qcode::decode_unchecked(&q))
            .flatten()
    })
}

/// The track number Q reports at `lba`, looking at up to three neighbours
/// when the frame there is not a position frame.
fn q_track<T: Transport + ?Sized>(dev: &mut T, lba: i64, lo: i64, hi: i64) -> Option<(u8, u8)> {
    for d in [0i64, -1, -2, -3] {
        let l = lba + d;
        if l < lo || l >= hi {
            continue;
        }
        if let Some(QFrame::Position { track, index, .. }) = read_q(dev, l) {
            // A neighbour stands in for `lba` only when it is on the same side.
            return Some((track, index));
        }
    }
    None
}

/// Finds where track `n`'s pregap begins between `prev_start` (exclusive) and
/// `start` by a binary search over the Q sub-channel. `None` when Q shows no
/// pregap or cannot be read.
fn find_pregap<T: Transport + ?Sized>(
    dev: &mut T,
    n: u8,
    prev_start: i64,
    start: i64,
) -> Option<i64> {
    match q_track(dev, start - 1, prev_start, start) {
        Some((t, 0)) if t == n => {}
        _ => return None,
    }
    // Invariant: Q at `hi` belongs to track n; at `lo` to an earlier track.
    let (mut lo, mut hi) = (prev_start, start - 1);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        match read_q(dev, mid) {
            Some(QFrame::Position { track, .. }) if track >= n => hi = mid,
            Some(QFrame::Position { .. }) => lo = mid,
            _ => {
                // A catalog or ISRC frame (or an unreadable one): decide from
                // the neighbours. Every branch narrows (lo, hi) or returns.
                if mid - 1 > lo {
                    if let Some(QFrame::Position { track, .. }) = read_q(dev, mid - 1) {
                        if track >= n {
                            hi = mid - 1;
                            continue;
                        }
                    }
                }
                match read_q(dev, mid + 1) {
                    // mid + 1 < hi here: it is on the earlier side.
                    Some(QFrame::Position { track, .. }) if track < n => lo = mid + 1,
                    // The boundary is at mid or mid + 1; the frame at mid
                    // carries no position, count it with the later track.
                    Some(QFrame::Position { .. }) => return Some(mid),
                    _ => return Some(hi),
                }
            }
        }
    }
    Some(hi)
}

fn text(cd: &Option<CdTextData>, ty: u8, track: u8) -> Option<String> {
    cd.as_ref()?
        .main()?
        .get(ty, track)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Reads CD-TEXT (READ TOC format 0101b). `None` when the disc has none.
pub fn read_cdtext<T: Transport + ?Sized>(dev: &mut T) -> Option<CdTextData> {
    let packs = read_cdtext_packs(dev);
    if packs.is_empty() {
        return None;
    }
    Some(cdtext::decode(&packs))
}

/// The raw CD-TEXT packs (READ TOC format 0101b); empty when the disc has
/// none or the drive does not report them.
pub fn read_cdtext_packs<T: Transport + ?Sized>(dev: &mut T) -> Vec<[u8; cdtext::PACK_LEN]> {
    let Ok(head) = fetch(dev, MmcCommand::read_toc(5, false, 0, 4), 4) else {
        return Vec::new();
    };
    if head.len() < 4 {
        return Vec::new();
    }
    let len = usize::from(u16::from_be_bytes([head[0], head[1]])) + 2;
    if len <= 4 {
        return Vec::new();
    }
    let len = len.min(4 + cdtext::MAX_PACKS * cdtext::PACK_LEN);
    match fetch(dev, MmcCommand::read_toc(5, false, 0, len as u16), len) {
        Ok(b) => cdtext::packs_from_toc(&b),
        Err(_) => Vec::new(),
    }
}

fn ascii(b: &[u8]) -> Option<String> {
    let s: String = b
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| char::from(c))
        .collect();
    (!s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric())).then_some(s)
}

/// The media catalog number by READ SUB-CHANNEL format 02h.
pub fn read_mcn<T: Transport + ?Sized>(dev: &mut T) -> Option<String> {
    let b = fetch(dev, MmcCommand::read_subchannel(2, 0, 24), 24).ok()?;
    if b.len() < 22 || b[4] != 0x02 || b[8] & 0x80 == 0 {
        return None;
    }
    ascii(&b[9..22])
        .filter(|s| s.len() == 13 && s.bytes().all(|c| c.is_ascii_digit()))
        .filter(|s| assigned(s))
}

/// A catalog number or ISRC that is set: discs without one often carry all
/// zeros (`000000000000`), which means "none".
pub fn assigned(code: &str) -> bool {
    !code.bytes().all(|b| b == b'0')
}

/// The ISRC of track `n` by READ SUB-CHANNEL format 03h.
pub fn read_isrc<T: Transport + ?Sized>(dev: &mut T, n: u8) -> Option<String> {
    let b = fetch(dev, MmcCommand::read_subchannel(3, n, 24), 24).ok()?;
    if b.len() < 21 || b[4] != 0x03 || b[8] & 0x80 == 0 {
        return None;
    }
    ascii(&b[9..21])
        .filter(|s| drivesalvage_formats::cue::valid_isrc(s))
        .filter(|s| assigned(s))
}

/// What [`read_disc`] does besides the TOC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscOptions {
    /// Search the Q sub-channel for pregaps (a few reads per track).
    pub pregaps: bool,
    /// READ SUB-CHANNEL for the MCN and ISRCs.
    pub subchannel: bool,
    pub cdtext: bool,
}

impl Default for DiscOptions {
    fn default() -> Self {
        DiscOptions {
            pregaps: true,
            subchannel: true,
            cdtext: true,
        }
    }
}

/// Reads the disc's structure and metadata.
pub fn read_disc<T: Transport + ?Sized>(dev: &mut T, o: DiscOptions) -> Result<DiscInfo, String> {
    let b = fetch(dev, MmcCommand::read_toc(0, false, 0, 804), 804)
        .map_err(|e| format!("READ TOC failed: {e} (is there a CD in the drive?)"))?;
    let toc = parse_toc(&b).map_err(|e| format!("READ TOC: {e}"))?;
    let leadout = toc
        .lead_out_lba
        .ok_or("the TOC has no lead-out; not a finalized CD")?;
    if toc.tracks.is_empty() {
        return Err("the TOC lists no tracks".into());
    }
    let mut notes = Vec::new();
    // Session numbers and lead-outs from the raw TOC.
    // (session, first track, last track, lead-out LBA)
    type SessionRow = (u8, Option<u8>, Option<u8>, Option<i64>);
    let mut sess: Vec<SessionRow> = Vec::new();
    match fetch(dev, MmcCommand::read_toc(2, false, 1, 4096), 4096)
        .ok()
        .and_then(|b| parse_raw_toc(&b).ok())
    {
        Some(raw) => {
            for s in raw.sessions() {
                sess.push((s.number, s.first_track, s.last_track, s.lead_out_lba));
            }
        }
        None => notes.push("raw TOC not readable; sessions inferred from the TOC".into()),
    }
    let mut tracks: Vec<TrackInfo> = Vec::new();
    for (i, t) in toc.tracks.iter().enumerate() {
        let session = sess
            .iter()
            .find(|s| {
                s.1.zip(s.2)
                    .is_some_and(|(a, z)| (a..=z).contains(&t.number))
            })
            .map_or(1, |s| s.0);
        let next = toc.tracks.get(i + 1);
        let end = match next {
            Some(n) => {
                let same = sess
                    .iter()
                    .find(|s| {
                        s.1.zip(s.2)
                            .is_some_and(|(a, z)| (a..=z).contains(&n.number))
                    })
                    .map_or(1, |s| s.0)
                    == session;
                if same {
                    n.start_lba
                } else {
                    sess.iter()
                        .find(|s| s.0 == session)
                        .and_then(|s| s.3)
                        .unwrap_or(n.start_lba - SESSION_GAP)
                }
            }
            None => leadout,
        };
        tracks.push(TrackInfo {
            number: t.number,
            session,
            audio: !t.control.data,
            start: t.start_lba,
            end,
            pregap_start: None,
            indexes: Vec::new(),
            pre_emphasis: !t.control.data && t.control.preemphasis_or_incremental,
            copy_permitted: t.control.copy_permitted,
            four_channel: !t.control.data && t.control.four_channel,
            isrc: None,
            title: None,
            performer: None,
            songwriter: None,
            composer: None,
        });
    }
    // Without a raw TOC an audio track followed by a data track at least
    // 11400 sectors later is taken to end a session (Enhanced CD).
    if sess.is_empty() {
        for i in 1..tracks.len() {
            if tracks[i - 1].audio
                && !tracks[i].audio
                && tracks[i].start - tracks[i - 1].start > SESSION_GAP
            {
                let s = tracks[i - 1].session;
                tracks[i - 1].end = tracks[i].start - SESSION_GAP;
                for t in &mut tracks[i..] {
                    t.session = s + 1;
                }
            }
        }
    }
    let sessions = tracks.iter().map(|t| t.session).max().unwrap_or(1);
    let starts: Vec<i64> = tracks.iter().map(|t| t.start).collect();
    let mut info = DiscInfo {
        accuraterip: DiscId::new(&starts, leadout),
        tracks,
        leadout,
        sessions,
        mcn: None,
        title: None,
        performer: None,
        cdtext: None,
        htoa_sectors: 0,
        notes,
    };
    if o.cdtext {
        info.cdtext = read_cdtext(dev);
        info.title = text(&info.cdtext, cdtext::TITLE, 0);
        info.performer = text(&info.cdtext, cdtext::PERFORMER, 0);
        for t in &mut info.tracks {
            t.title = text(&info.cdtext, cdtext::TITLE, t.number);
            t.performer = text(&info.cdtext, cdtext::PERFORMER, t.number);
            t.songwriter = text(&info.cdtext, cdtext::SONGWRITER, t.number);
            t.composer = text(&info.cdtext, cdtext::COMPOSER, t.number);
        }
    }
    if o.subchannel {
        info.mcn = read_mcn(dev);
        for t in info.tracks.iter_mut().filter(|t| t.audio) {
            t.isrc = read_isrc(dev, t.number);
        }
    }
    if let Some(t1) = info.tracks.first() {
        if t1.audio && t1.start > 0 {
            info.htoa_sectors = t1.start;
            info.tracks[0].pregap_start = Some(0);
        }
    }
    if o.pregaps {
        for i in 1..info.tracks.len() {
            let (prev, cur) = (&info.tracks[i - 1], &info.tracks[i]);
            if !cur.audio || !prev.audio || prev.session != cur.session {
                continue;
            }
            let (n, ps, s) = (cur.number, prev.start, cur.start);
            info.tracks[i].pregap_start = find_pregap(dev, n, ps, s);
        }
    }
    Ok(info)
}

/// Updates pregaps and indexes from the Q frames of a rip: `(drive LBA, frame)`
/// in ascending LBA order.
pub fn apply_q(info: &mut DiscInfo, frames: &[(i64, QFrame)]) {
    let mut first_index: std::collections::BTreeMap<(u8, u8), i64> = Default::default();
    let mut mcn = None;
    let mut isrcs: std::collections::BTreeMap<u8, String> = Default::default();
    let mut last_track = 0u8;
    let mut last_pos: Option<(u8, u8)> = None;
    let mut last_other: Option<i64> = None;
    for &(lba, f) in frames {
        match f {
            QFrame::Position { track, index, .. } => {
                // A catalog or ISRC frame right before the first frame of a
                // new index replaced a position frame there; the boundary may
                // be one sector earlier. Count that frame with the new index
                // (the frame before it still showed the old one).
                let at = match (last_other, last_pos) {
                    (Some(o), Some(p)) if o + 1 == lba && p != (track, index) => o,
                    _ => lba,
                };
                first_index.entry((track, index)).or_insert(at);
                last_track = track;
                last_pos = Some((track, index));
                last_other = None;
                continue;
            }
            QFrame::Catalog { mcn: m, .. } => {
                let m = String::from_utf8_lossy(&m).into_owned();
                if assigned(&m) {
                    mcn.get_or_insert(m);
                }
            }
            QFrame::Isrc { isrc, .. } if last_track > 0 => {
                let i = String::from_utf8_lossy(&isrc).into_owned();
                if assigned(&i) {
                    isrcs.entry(last_track).or_insert(i);
                }
            }
            _ => {}
        }
        last_other = Some(lba);
    }
    if info.mcn.is_none() {
        info.mcn = mcn;
    }
    for t in info.tracks.iter_mut().filter(|t| t.audio) {
        if t.isrc.is_none() {
            t.isrc = isrcs.get(&t.number).cloned();
        }
        if t.number != 1 || t.start == 0 {
            if let Some(&p) = first_index.get(&(t.number, 0)) {
                if p < t.start {
                    t.pregap_start = Some(p);
                }
            }
        }
        t.indexes = first_index
            .iter()
            .filter(|((n, i), &l)| *n == t.number && *i >= 2 && l > t.start && l < t.end)
            .map(|((_, i), &l)| (*i, l))
            .collect();
    }
}

/// The CD-TEXT field names this crate reports.
pub fn field_name(ty: u8) -> &'static str {
    cdtext::TEXT_TYPES
        .iter()
        .find(|(t, _)| *t == ty)
        .map_or("unknown", |(_, n)| n)
}

#[cfg(test)]
mod code_tests {
    use super::*;
    use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};

    /// Answers READ SUB-CHANNEL with an ISRC or catalog of all zeros, as a
    /// drive does for a burned disc without codes.
    struct Zeros;
    impl MmcDevice for Zeros {
        fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            if cdb[0] != 0x42 {
                return MmcReply::sense(5, 0x20, 0);
            }
            let mut r = [0u8; 24];
            r[3] = 20;
            r[4] = cdb[3];
            r[8] = 0x80;
            r[9..22].fill(b'0');
            let n = r.len().min(buf.len());
            buf[..n].copy_from_slice(&r[..n]);
            MmcReply::Good { transferred: n }
        }
    }

    #[test]
    fn all_zero_codes_are_no_codes() {
        assert!(!assigned("000000000000"));
        assert!(assigned("NOXYZ2600001"));
        let mut t = MockTransport::new().with_mmc(Zeros);
        assert_eq!(read_isrc(&mut t, 1), None);
        assert_eq!(read_mcn(&mut t), None);
    }
}
