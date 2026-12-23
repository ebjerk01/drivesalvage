// SPDX-License-Identifier: GPL-3.0-or-later
//! Audio CD test bench: a synthetic audio CD with known PCM and metadata, and an
//! [`AudioDrive`] model in front of the [`VirtualDrive`] that has a read offset,
//! may or may not read into the lead-in and lead-out, reports C2 error pointers
//! and returns injected damage.
//!
//! - [`AudioCdSpec`] describes the disc: tracks with pregaps (index 00), extra
//!   indexes, hidden track one audio (track 1 index 01 after LBA 0), ISRCs,
//!   pre-emphasis, a media catalog number, CD-TEXT, and optionally a data track
//!   in a second session (Enhanced CD). [`AudioCdSpec::medium`] builds the
//!   [`Medium`]; [`AudioCdSpec::pcm`] gives the true PCM of any sample range, the
//!   reference a rip is compared with.
//! - The Q sub-channel carries mode 1 position frames, with a mode 2 (catalog)
//!   frame at LBAs ending in 10 and a mode 3 (ISRC) frame at LBAs ending in 60
//!   of every hundred, when set. CD-TEXT packs are encoded with
//!   `drivesalvage_formats::cdtext` and answered by READ TOC format 0101b.
//! - [`AudioDrive`] answers READ CD of audio sectors itself: drive position `p`
//!   (in samples, LBA x 588) returns the true sample `p - offset`, so a ripper
//!   must correct by `offset` samples; samples outside the disc (lead-in,
//!   lead-out) are silence. READ CD outside the program area fails with LOGICAL
//!   BLOCK ADDRESS OUT OF RANGE unless the drive is configured to over-read.
//!   Sub-channel follows the sector, not the offset. GET CONFIGURATION and mode
//!   page 2Ah report C2 pointers when enabled. Everything else goes to the
//!   virtual drive.
//! - [`Fault`]s damage chosen drive sectors: transient errors with C2 flags,
//!   silent corruption (no C2), flaky bytes that differ on every read, and
//!   unreadable sectors (MEDIUM ERROR) for the first n reads.
//!
//! Provenance: ECMA-130 22.3 (Q modes 1-3), MMC-6 6.19 READ CD (C2 error
//! pointers Table 355, formatted Q Table 357), MMC-6 feature 001Eh (CD Read: C2
//! Flags) and MMC-3 r10g 6.3.11 page 2Ah byte 5 (C2 Pointers supported, CD-DA
//! stream is accurate). The read offset model follows the public description of
//! drive read offsets (a constant shift of the audio stream, in samples, relative
//! to the sector addresses). Original code; test bench only, no protection
//! behaviour of any kind.

use std::collections::HashMap;
use std::ops::Range;

use drivesalvage_cdsector::{build_sector, Mode, Msf, SECTOR_SIZE};
use drivesalvage_formats::cdtext;
use drivesalvage_formats::qcode;
use drivesalvage_formats::subq::{self, SUB_LEN};
use drivesalvage_formats::{
    CdText, Content, DiscLayout, DiscType, Extent, ExtentData, FormatError, ImageFile, Index,
    Sector, SectorFormat, SectorSource, Session, Track, TrackMode,
};
use drivesalvage_transport::mmc::{C2Field, MainChannel, ReadCdRequest, SectorType, Subchannel};
use drivesalvage_transport::mock::{MmcDevice, MmcReply};

use crate::drive::VirtualDrive;
use crate::medium::{MediaKind, Medium};
use crate::readcd::formatted_q;
use crate::sense::{Completion, Sense};
use crate::Error;

/// Samples (stereo frames) per CD sector.
pub const SAMPLES_PER_SECTOR: i64 = 588;
/// Sectors between the lead-out of one session and the first track of the next
/// (lead-out 6750 + lead-in 4500 + pregap 150).
pub const SESSION_GAP: i64 = 11_400;

/// One track of a synthetic disc.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrackSpec {
    /// Sectors from index 01 to the end of the track.
    pub sectors: u32,
    /// Index 00 sectors before index 01. For track 1 these follow LBA 0: hidden
    /// track one audio.
    pub pregap: u32,
    /// Further indexes (02, 03, ...) at these sector offsets from index 01.
    pub extra_indexes: Vec<u32>,
    pub isrc: Option<String>,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub pre_emphasis: bool,
    /// Silence (all-zero samples) in the last `silent_tail` sectors.
    pub silent_tail: u32,
}

/// A synthetic audio CD.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AudioCdSpec {
    pub tracks: Vec<TrackSpec>,
    pub catalog: Option<String>,
    pub title: Option<String>,
    pub performer: Option<String>,
    /// Seeds the PCM generator.
    pub seed: u64,
    /// A Mode 1 data track of this many sectors in a second session (Enhanced
    /// CD).
    pub data_session: Option<u32>,
}

fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl AudioCdSpec {
    /// A plain disc: `n` tracks of `sectors` sectors, 2-second pregaps from
    /// track 2 on, silence at the end of the last track.
    pub fn simple(n: usize, sectors: u32, seed: u64) -> AudioCdSpec {
        let tracks = (0..n)
            .map(|i| TrackSpec {
                sectors,
                pregap: if i == 0 { 0 } else { 150 },
                silent_tail: if i + 1 == n { 10 } else { 0 },
                ..TrackSpec::default()
            })
            .collect();
        AudioCdSpec {
            tracks,
            seed,
            ..AudioCdSpec::default()
        }
    }

    /// `(first LBA of the region, LBA of index 01, end)` of each audio track.
    pub fn regions(&self) -> Vec<(i64, i64, i64)> {
        let mut at = 0i64;
        self.tracks
            .iter()
            .map(|t| {
                let first = at;
                let start = first + i64::from(t.pregap);
                at = start + i64::from(t.sectors);
                (first, start, at)
            })
            .collect()
    }

    /// Lead-out of the audio session.
    pub fn audio_leadout(&self) -> i64 {
        self.regions().last().map_or(0, |r| r.2)
    }

    /// The true PCM sample (left, right) at absolute sample position `s`
    /// (LBA x 588 + n): silence outside the audio session and in silent tails.
    pub fn sample(&self, s: i64) -> (i16, i16) {
        if s < 0 || s >= self.audio_leadout() * SAMPLES_PER_SECTOR {
            return (0, 0);
        }
        let lba = s.div_euclid(SAMPLES_PER_SECTOR);
        for ((_, _, end), t) in self.regions().iter().zip(&self.tracks) {
            if lba < *end {
                if lba >= end - i64::from(t.silent_tail) {
                    return (0, 0);
                }
                break;
            }
        }
        let h = mix(self.seed ^ (s as u64).wrapping_mul(0x2545_F491_4F6C_DD1D));
        // A triangle wave plus noise: compressible, never constant.
        let tri = |p: i64| -> i64 { (p % 400 - 200).abs() * 120 - 12_000 };
        let l = tri(s) + i64::from((h & 0x3FF) as i16) - 512;
        let r = tri(s + 133) / 2 + i64::from(((h >> 16) & 0x7FF) as i16) - 1024;
        (l as i16, r as i16)
    }

    /// The true PCM (16-bit little-endian, left then right) of `n` samples from
    /// absolute sample position `start`.
    pub fn pcm(&self, start: i64, n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n * 4);
        let regions = self.regions();
        let end = self.audio_leadout() * SAMPLES_PER_SECTOR;
        for s in start..start + n as i64 {
            if s < 0 || s >= end {
                v.extend_from_slice(&[0; 4]);
                continue;
            }
            let lba = s.div_euclid(SAMPLES_PER_SECTOR);
            let silent = regions
                .iter()
                .zip(&self.tracks)
                .any(|((_, _, e), t)| lba < *e && lba >= e - i64::from(t.silent_tail));
            let (l, r) = if silent { (0, 0) } else { self.sample(s) };
            v.extend_from_slice(&l.to_le_bytes());
            v.extend_from_slice(&r.to_le_bytes());
        }
        v
    }

    /// The CD-TEXT packs of this disc (empty without any text).
    pub fn cdtext_packs(&self) -> Vec<[u8; cdtext::PACK_LEN]> {
        let mut titles = Vec::new();
        let mut performers = Vec::new();
        if let Some(t) = &self.title {
            titles.push((0u8, t.clone()));
        }
        if let Some(p) = &self.performer {
            performers.push((0u8, p.clone()));
        }
        for (i, t) in self.tracks.iter().enumerate() {
            let n = (i + 1) as u8;
            if let Some(s) = &t.title {
                titles.push((n, s.clone()));
            }
            if let Some(s) = &t.performer {
                performers.push((n, s.clone()));
            }
        }
        if titles.is_empty() && performers.is_empty() {
            return Vec::new();
        }
        let mut fields = Vec::new();
        if !titles.is_empty() {
            fields.push((cdtext::TITLE, titles));
        }
        if !performers.is_empty() {
            fields.push((cdtext::PERFORMER, performers));
        }
        cdtext::encode(&cdtext::EncodeInput {
            first_track: 1,
            last_track: self.tracks.len() as u8,
            fields,
        })
    }

    /// The disc layout.
    pub fn layout(&self) -> Result<DiscLayout, Error> {
        if self.tracks.is_empty() || self.tracks.len() > 98 {
            return Err(Error::Invalid("1 to 98 audio tracks".into()));
        }
        let mut l = DiscLayout {
            catalog: self.catalog.clone(),
            cdtext: CdText {
                title: self.title.clone(),
                performer: self.performer.clone(),
                songwriter: None,
            },
            files: vec![ImageFile::binary("synthetic", "synthetic".into(), 0)],
            cdtext_packs: self.cdtext_packs().iter().map(|p| p.to_vec()).collect(),
            ..DiscLayout::default()
        };
        for (i, ((first, start, end), t)) in
            self.regions().into_iter().zip(&self.tracks).enumerate()
        {
            if t.sectors == 0 {
                return Err(Error::Invalid(format!("track {} has no sectors", i + 1)));
            }
            let mut indexes = Vec::new();
            if start > first {
                indexes.push(Index {
                    number: 0,
                    lba: first,
                });
            }
            indexes.push(Index {
                number: 1,
                lba: start,
            });
            for (k, &off) in t.extra_indexes.iter().enumerate() {
                indexes.push(Index {
                    number: 2 + k as u8,
                    lba: start + i64::from(off),
                });
            }
            l.tracks.push(Track {
                number: (i + 1) as u8,
                session: 1,
                mode: TrackMode::Audio,
                format: SectorFormat::Raw2352,
                flags: drivesalvage_formats::Flags {
                    pre_emphasis: t.pre_emphasis,
                    ..Default::default()
                },
                isrc: t.isrc.clone(),
                cdtext: CdText {
                    title: t.title.clone(),
                    performer: t.performer.clone(),
                    songwriter: None,
                },
                indexes,
                pregap_unstored: 0,
                postgap_unstored: 0,
                first,
                end,
                rems: Vec::new(),
            });
            l.extents.push(Extent {
                start: first,
                sectors: (end - first) as u64,
                track: i,
                data: ExtentData::Stored {
                    file: 0,
                    offset: (first.max(0) as u64) * 2352,
                },
            });
        }
        let audio_end = self.audio_leadout();
        l.sessions.push(Session {
            number: 1,
            disc_type: DiscType::CdDaOrCdRom,
            first_track: 0,
            last_track: self.tracks.len() - 1,
            leadout: audio_end,
            ccd_pregap: None,
        });
        if let Some(n) = self.data_session {
            let start = audio_end + SESSION_GAP;
            let first = start - 150;
            let end = start + i64::from(n.max(1));
            let i = l.tracks.len();
            l.tracks.push(Track {
                number: (i + 1) as u8,
                session: 2,
                mode: TrackMode::Mode1,
                format: SectorFormat::Raw2352,
                flags: drivesalvage_formats::Flags::default(),
                isrc: None,
                cdtext: CdText::default(),
                indexes: vec![
                    Index {
                        number: 0,
                        lba: first,
                    },
                    Index {
                        number: 1,
                        lba: start,
                    },
                ],
                pregap_unstored: 0,
                postgap_unstored: 0,
                first,
                end,
                rems: Vec::new(),
            });
            l.extents.push(Extent {
                start: first,
                sectors: (end - first) as u64,
                track: i,
                data: ExtentData::Stored { file: 0, offset: 0 },
            });
            l.sessions.push(Session {
                number: 2,
                disc_type: DiscType::CdDaOrCdRom,
                first_track: i,
                last_track: i,
                leadout: end,
                ccd_pregap: None,
            });
        }
        l.validate().map_err(Error::Invalid)?;
        Ok(l)
    }

    /// The disc as a medium for the virtual drive (a pressed CD-ROM).
    pub fn medium(&self) -> Result<Medium, Error> {
        let layout = self.layout()?;
        let src = SynthSource {
            spec: self.clone(),
            layout,
        };
        Medium::new(Box::new(src), Some(MediaKind::CdRom), "synthetic audio CD")
    }

    /// The user data of sector `lba` of the data track: a pattern of the LBA.
    pub fn data_user(lba: i64) -> Vec<u8> {
        (0..2048)
            .map(|i| (mix((lba as u64) ^ ((i as u64) << 32)) & 0xFF) as u8)
            .collect()
    }
}

/// The sector source behind [`AudioCdSpec::medium`].
struct SynthSource {
    spec: AudioCdSpec,
    layout: DiscLayout,
}

impl SectorSource for SynthSource {
    fn layout(&self) -> &DiscLayout {
        &self.layout
    }

    fn read(&mut self, lba: i64) -> Result<Sector, FormatError> {
        let t = self
            .layout
            .track_at(lba)
            .ok_or_else(|| FormatError::Layout(format!("LBA {lba} is outside every track")))?;
        let track = &self.layout.tracks[t];
        let mut raw = Box::new([0u8; SECTOR_SIZE]);
        if track.mode == TrackMode::Audio {
            raw.copy_from_slice(&self.spec.pcm(lba * SAMPLES_PER_SECTOR, 588));
        } else {
            let msf = Msf::from_lba(lba as i32)
                .ok_or_else(|| FormatError::Layout(format!("LBA {lba} has no MSF")))?;
            let s = build_sector(Mode::Mode1, msf, &AudioCdSpec::data_user(lba))
                .map_err(|e| FormatError::Layout(format!("{e:?}")))?;
            raw.copy_from_slice(&s);
        }
        let mut sub = subq::generate(&self.layout, lba).unwrap_or([0u8; SUB_LEN]);
        let control = track.flags.control(track.mode);
        let aframe = ((lba + 150).rem_euclid(75)) as u8;
        let special = match lba.rem_euclid(100) {
            10 => self
                .layout
                .catalog
                .as_deref()
                .and_then(|c| qcode::catalog_q(control, c, aframe)),
            60 => track
                .isrc
                .as_deref()
                .and_then(|i| qcode::isrc_q(control, i, aframe)),
            _ => None,
        };
        if let Some(q) = special {
            sub[12..24].copy_from_slice(&q);
        }
        Ok(Sector {
            lba,
            track: t,
            content: Content::Raw(raw),
            sub: Some(sub),
            sub_from_cdg: false,
        })
    }
}

/// What a fault does to a drive sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
    /// The first `reads` reads return the bytes corrupted, with their C2 bits
    /// set; later reads are clean.
    Transient { reads: u32 },
    /// The first `reads` reads return the bytes corrupted without C2 bits.
    Silent { reads: u32 },
    /// Every read corrupts each byte with probability 1/4, differently each
    /// time, and flags the corrupted ones.
    Flaky,
    /// The first `reads` reads fail with MEDIUM ERROR, UNRECOVERED READ ERROR.
    Unreadable { reads: u32 },
    /// The first `reads` reads return the same wrong bytes every time,
    /// without C2 bits (a drive that conceals an error identically); later
    /// reads are clean. `u32::MAX`: never caught by re-reading.
    Concealed { reads: u32 },
}

/// Damage at a drive sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    /// Drive LBA (as addressed by READ CD).
    pub lba: i64,
    /// Bytes of the 2352 affected.
    pub bytes: Range<usize>,
    pub kind: FaultKind,
}

/// A drive model for audio ripping in front of a [`VirtualDrive`].
#[derive(Debug)]
pub struct AudioDrive {
    inner: VirtualDrive,
    /// Read offset in samples: drive position `p` returns the true sample
    /// `p - offset`.
    pub offset: i32,
    /// READ CD before LBA 0 (down to -150) is allowed.
    pub overread_lead_in: bool,
    /// READ CD of up to 100 sectors past the audio session's lead-out is
    /// allowed.
    pub overread_lead_out: bool,
    /// Only the first READ CD that touches the lead-out reads (a probe
    /// passes); every later one fails with LOGICAL BLOCK ADDRESS OUT OF
    /// RANGE. Needs `overread_lead_out` off.
    pub lead_out_once: bool,
    lead_out_used: bool,
    /// C2 error pointers are reported.
    pub c2: bool,
    faults: Vec<Fault>,
    reads: HashMap<i64, u32>,
    read_cd_commands: u64,
}

impl AudioDrive {
    /// A drive with offset 0, C2 support and no over-read.
    pub fn new(inner: VirtualDrive) -> AudioDrive {
        AudioDrive {
            inner,
            offset: 0,
            overread_lead_in: false,
            overread_lead_out: false,
            lead_out_once: false,
            lead_out_used: false,
            c2: true,
            faults: Vec::new(),
            reads: HashMap::new(),
            read_cd_commands: 0,
        }
    }

    /// [`AudioDrive::new`] with `medium` loaded.
    pub fn with_medium(medium: Medium) -> AudioDrive {
        AudioDrive::new(VirtualDrive::with_medium(Default::default(), medium))
    }

    pub fn with_offset(mut self, offset: i32) -> AudioDrive {
        self.offset = offset;
        self
    }

    pub fn with_fault(mut self, f: Fault) -> AudioDrive {
        self.faults.push(f);
        self
    }

    pub fn inner(&self) -> &VirtualDrive {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut VirtualDrive {
        &mut self.inner
    }

    /// How often drive sector `lba` was read with READ CD.
    pub fn reads_of(&self, lba: i64) -> u32 {
        self.reads.get(&lba).copied().unwrap_or(0)
    }

    /// READ CD commands answered.
    pub fn read_cd_commands(&self) -> u64 {
        self.read_cd_commands
    }

    /// The readable drive LBAs of the audio session.
    fn readable(&self, m: &Medium) -> Range<i64> {
        let l = m.layout();
        let end = l.sessions.first().map_or(0, |s| s.leadout);
        let lo = if self.overread_lead_in { -150 } else { 0 };
        let hi = if self.overread_lead_out {
            end + 100
        } else {
            end
        };
        lo..hi
    }

    fn is_audio(m: &Medium, lba: i64) -> bool {
        m.track_index(lba)
            .is_some_and(|t| m.layout().tracks[t].mode == TrackMode::Audio)
    }

    /// The true 2352 bytes of disc sector `lba` (silence off the disc).
    fn true_sector(m: &mut Medium, lba: i64) -> [u8; SECTOR_SIZE] {
        if !AudioDrive::is_audio(m, lba) {
            return [0u8; SECTOR_SIZE];
        }
        match m.read_raw(lba) {
            Ok(s) => *s.data,
            Err(_) => [0u8; SECTOR_SIZE],
        }
    }

    fn sub_of(m: &mut Medium, lba: i64) -> [u8; SUB_LEN] {
        if let Ok(s) = m.read_raw(lba) {
            return s.sub;
        }
        // Lead-in or lead-out: a lead-out position frame (TNO AAh).
        let mut sub = [0u8; SUB_LEN];
        let rel = (lba - m.layout().sessions.first().map_or(0, |s| s.leadout)).max(0) as u32;
        let mut q = subq::position_q(0, 0, 1, rel, lba);
        q[1] = 0xAA;
        let crc = subq::crc16(&q[..10]);
        q[10..].copy_from_slice(&crc.to_be_bytes());
        sub[12..24].copy_from_slice(&q);
        sub
    }

    fn read_cd(&mut self, cdb: &[u8], buf: &mut [u8]) -> Option<Completion> {
        let req = ReadCdRequest::from_cdb(cdb)?;
        let main_audio = match req.main {
            MainChannel::Raw => true,
            MainChannel::UserData => req.sector_type == SectorType::CdDa,
            MainChannel::None => true,
        };
        if !main_audio || !matches!(req.sector_type, SectorType::Any | SectorType::CdDa) {
            return None;
        }
        if req.sub == Subchannel::Rw {
            return None;
        }
        if !self.inner.is_ready() || self.inner.pending_unit_attention().is_some() {
            return None;
        }
        let lba = i64::from(i32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]));
        let count = (i64::from(cdb[6]) << 16) | (i64::from(cdb[7]) << 8) | i64::from(cdb[8]);
        let offset = i64::from(self.offset);
        let c2_wanted = req.c2 != C2Field::None;
        let readable = {
            let m = self.inner.medium()?;
            // Only audio requests are modelled; a range touching a data track
            // goes to the virtual drive.
            if (lba..lba + count).any(|l| m.track_index(l).is_some() && !AudioDrive::is_audio(m, l))
            {
                return None;
            }
            self.readable(m)
        };
        self.read_cd_commands += 1;
        if c2_wanted && !self.c2 {
            return Some(Completion::check(Sense::INVALID_FIELD, 0));
        }
        if count == 0 {
            return Some(Completion::good(0));
        }
        let end = readable.end;
        let once = self.lead_out_once && !self.lead_out_used && !self.overread_lead_out;
        let hi = if once { end + 100 } else { end };
        if lba < readable.start || lba + count > hi {
            return Some(Completion::check(Sense::LBA_OUT_OF_RANGE.at(lba), 0));
        }
        if once && lba + count > end {
            self.lead_out_used = true;
        }
        let m = self.inner.medium_mut()?;
        let mut off = 0usize;
        let mut cache: HashMap<i64, [u8; SECTOR_SIZE]> = HashMap::new();
        for l in lba..lba + count {
            // Main channel: true samples [l*588 - offset, +588).
            let first = l * SAMPLES_PER_SECTOR - offset;
            let mut main = [0u8; SECTOR_SIZE];
            for k in 0..SAMPLES_PER_SECTOR {
                let s = first + k;
                let t = s.div_euclid(SAMPLES_PER_SECTOR);
                let at = (s.rem_euclid(SAMPLES_PER_SECTOR) * 4) as usize;
                let sec = cache
                    .entry(t)
                    .or_insert_with(|| AudioDrive::true_sector(m, t));
                let k4 = (k * 4) as usize;
                main[k4..k4 + 4].copy_from_slice(&sec[at..at + 4]);
            }
            if cache.len() > 8 {
                cache.retain(|&t, _| t >= l - 2);
            }
            let n = self.reads.entry(l).or_insert(0);
            let read_no = *n;
            *n += 1;
            let mut c2 = [0u8; 294];
            for f in self.faults.iter().filter(|f| f.lba == l) {
                let bytes = f.bytes.start.min(SECTOR_SIZE)..f.bytes.end.min(SECTOR_SIZE);
                let h = mix((l as u64) ^ (u64::from(read_no) << 40) ^ 0xC2);
                match f.kind {
                    FaultKind::Unreadable { reads } if read_no < reads => {
                        return Some(Completion::check(Sense::UNRECOVERED_READ.at(l), off));
                    }
                    FaultKind::Transient { reads } | FaultKind::Silent { reads }
                        if read_no < reads =>
                    {
                        let flag = matches!(f.kind, FaultKind::Transient { .. });
                        for i in bytes.clone() {
                            main[i] ^= 1 + (mix(h ^ i as u64) % 255) as u8;
                            if flag {
                                c2[i / 8] |= 0x80 >> (i % 8);
                            }
                        }
                    }
                    FaultKind::Concealed { reads } if read_no < reads => {
                        // The same corruption on every read: no read number.
                        let h0 = mix((l as u64) ^ 0xC0_C0A1);
                        for i in bytes.clone() {
                            main[i] ^= 1 + (mix(h0 ^ i as u64) % 255) as u8;
                        }
                    }
                    FaultKind::Flaky => {
                        for i in bytes.clone() {
                            let r = mix(h ^ ((i as u64) << 8));
                            if r.is_multiple_of(4) {
                                main[i] ^= 1 + ((r >> 8) % 255) as u8;
                                c2[i / 8] |= 0x80 >> (i % 8);
                            }
                        }
                    }
                    _ => {}
                }
            }
            let mut out: Vec<u8> = Vec::with_capacity(SECTOR_SIZE + 296 + 96);
            if req.main != MainChannel::None {
                out.extend_from_slice(&main);
            }
            match req.c2 {
                C2Field::None => {}
                C2Field::Flags => out.extend_from_slice(&c2),
                C2Field::FlagsAndBlockError => {
                    out.push(c2.iter().fold(0, |a, &b| a | b));
                    out.push(0);
                    out.extend_from_slice(&c2);
                }
            }
            match req.sub {
                Subchannel::None | Subchannel::Rw => {}
                Subchannel::RawPw => {
                    out.extend_from_slice(&subq::interleave(&AudioDrive::sub_of(m, l)))
                }
                Subchannel::Q => out.extend_from_slice(&formatted_q(&AudioDrive::sub_of(m, l))),
            }
            if off + out.len() > buf.len() {
                break;
            }
            buf[off..off + out.len()].copy_from_slice(&out);
            off += out.len();
        }
        Some(Completion::good(off))
    }

    /// Sets the C2 flag of feature 001Eh (CD Read) in a GET CONFIGURATION reply.
    fn patch_configuration(&self, buf: &mut [u8], n: usize) {
        let n = n.min(buf.len());
        let mut i = 8;
        while i + 4 <= n {
            let code = u16::from_be_bytes([buf[i], buf[i + 1]]);
            let len = usize::from(buf[i + 3]);
            if code == 0x001E && i + 4 < n && len >= 4 {
                if self.c2 {
                    buf[i + 4] |= 0x02;
                } else {
                    buf[i + 4] &= !0x02;
                }
            }
            i += 4 + len;
        }
    }

    /// Sets C2 Pointers supported and CD-DA Stream is Accurate in page 2Ah of a
    /// MODE SENSE (10) reply.
    fn patch_mode_sense10(&self, buf: &mut [u8], n: usize) {
        let n = n.min(buf.len());
        if n < 8 {
            return;
        }
        let mut i = 8 + usize::from(u16::from_be_bytes([buf[6], buf[7]]));
        while i + 2 <= n {
            let code = buf[i] & 0x3F;
            let len = usize::from(buf[i + 1]);
            if code == 0x2A && i + 5 < n {
                if self.c2 {
                    buf[i + 5] |= 0x12;
                } else {
                    buf[i + 5] &= !0x10;
                }
            }
            i += 2 + len;
        }
    }
}

impl MmcDevice for AudioDrive {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        match cdb.first() {
            Some(0xBE) => match self.read_cd(cdb, buf) {
                Some(c) => c.into(),
                None => self.inner.command(cdb, buf).into(),
            },
            Some(0x46) => {
                let c = self.inner.command(cdb, buf);
                if c.is_good() {
                    self.patch_configuration(buf, c.transferred);
                }
                c.into()
            }
            Some(0x5A) => {
                let c = self.inner.command(cdb, buf);
                if c.is_good() {
                    self.patch_mode_sense10(buf, c.transferred);
                }
                c.into()
            }
            _ => self.inner.command(cdb, buf).into(),
        }
    }

    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        self.inner.command_out(cdb, data).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_transport::mmc::MmcCommand;
    use drivesalvage_transport::Transport;

    fn spec() -> AudioCdSpec {
        let mut s = AudioCdSpec::simple(3, 300, 7);
        s.catalog = Some("0123456789012".into());
        s.tracks[1].isrc = Some("USRC17607839".into());
        s.tracks[0].pregap = 40; // hidden track one audio
        s.tracks[2].extra_indexes = vec![100];
        s.title = Some("Album".into());
        s.tracks[0].title = Some("One".into());
        s
    }

    fn read(t: &mut impl Transport, lba: i32, n: u32, req: ReadCdRequest) -> Vec<u8> {
        let per = req.bytes_per_sector().unwrap();
        let mut buf = vec![0u8; per * n as usize];
        t.mmc_in(&MmcCommand::read_cd(lba, n, req), &mut buf)
            .unwrap();
        buf
    }

    #[test]
    fn offset_shifts_main_channel_only() {
        let s = spec();
        for offset in [0i32, 6, -30, 667, -1200] {
            let mut d = AudioDrive::with_medium(s.medium().unwrap()).with_offset(offset);
            d.overread_lead_in = true;
            d.overread_lead_out = true;
            let mut t = drivesalvage_transport::mock::MockTransport::new().with_mmc(d);
            let req = ReadCdRequest {
                sub: Subchannel::Q,
                ..ReadCdRequest::raw(C2Field::None)
            };
            for lba in [0i32, 5, 339, 939] {
                let b = read(&mut t, lba, 2, req);
                let want = s.pcm(i64::from(lba) * 588 - i64::from(offset), 588);
                assert_eq!(&b[..2352], &want[..], "offset {offset} lba {lba}");
                // Q follows the sector: absolute time of the LBA.
                let mut q = [0u8; 12];
                q.copy_from_slice(&b[2352..2364]);
                if lba % 100 != 10 && lba % 100 != 60 {
                    assert_eq!(subq::q_absolute_lba(&q), Some(i64::from(lba)));
                }
            }
        }
    }

    #[test]
    fn metadata_and_ranges() {
        let s = spec();
        let d = AudioDrive::with_medium(s.medium().unwrap());
        let mut t = drivesalvage_transport::mock::MockTransport::new().with_mmc(d);
        let req = ReadCdRequest {
            sub: Subchannel::Q,
            ..ReadCdRequest::raw(C2Field::Flags)
        };
        // Catalog at LBA 10, ISRC of track 2 at LBA 460 (track 2: 340..790).
        let b = read(&mut t, 10, 1, req);
        let mut q = [0u8; 12];
        q.copy_from_slice(&b[2352 + 294..2352 + 294 + 12]);
        assert!(matches!(
            qcode::decode(&q),
            Some(qcode::QFrame::Catalog { .. })
        ));
        let b = read(&mut t, 460, 1, req);
        q.copy_from_slice(&b[2352 + 294..2352 + 294 + 12]);
        assert_eq!(
            qcode::decode(&q),
            Some(qcode::QFrame::Isrc {
                control: 0,
                isrc: *b"USRC17607839"
            })
        );
        // No over-read: the lead-out and the lead-in are out of range.
        let end = s.audio_leadout() as i32;
        let mut buf = vec![0u8; 2352 + 294 + 16];
        assert!(t
            .mmc_in(&MmcCommand::read_cd(end, 1, req), &mut buf)
            .is_err());
        assert!(t
            .mmc_in(&MmcCommand::read_cd(-1, 1, req), &mut buf)
            .is_err());
        // CD-TEXT through READ TOC format 5.
        let mut toc = vec![0u8; 2000];
        let o = t
            .mmc_in(&MmcCommand::read_toc(5, false, 0, 2000), &mut toc)
            .unwrap();
        let packs = cdtext::packs_from_toc(&toc[..o.transferred]);
        let text = cdtext::decode(&packs);
        assert_eq!(text.main().unwrap().get(cdtext::TITLE, 0), Some("Album"));
        assert_eq!(text.main().unwrap().get(cdtext::TITLE, 1), Some("One"));
    }

    #[test]
    fn faults() {
        let s = spec();
        let d = AudioDrive::with_medium(s.medium().unwrap())
            .with_fault(Fault {
                lba: 100,
                bytes: 10..20,
                kind: FaultKind::Transient { reads: 1 },
            })
            .with_fault(Fault {
                lba: 101,
                bytes: 0..4,
                kind: FaultKind::Unreadable { reads: 2 },
            });
        let mut t = drivesalvage_transport::mock::MockTransport::new().with_mmc(d);
        let req = ReadCdRequest::raw(C2Field::Flags);
        let b = read(&mut t, 100, 1, req);
        assert_ne!(&b[..2352], &s.pcm(100 * 588, 588)[..]);
        assert_eq!(b[2352 + 1], 0x3F);
        assert_eq!(b[2352 + 2], 0xF0);
        let b = read(&mut t, 100, 1, req);
        assert_eq!(&b[..2352], &s.pcm(100 * 588, 588)[..]);
        assert!(b[2352..].iter().all(|&x| x == 0));
        let mut buf = vec![0u8; 2646];
        for _ in 0..2 {
            assert!(t
                .mmc_in(&MmcCommand::read_cd(101, 1, req), &mut buf)
                .is_err());
        }
        assert!(t
            .mmc_in(&MmcCommand::read_cd(101, 1, req), &mut buf)
            .is_ok());
    }
}
