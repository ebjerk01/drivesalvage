// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic DV frames and a synthetic tape for the simulated camcorder.
//!
//! Frames are real DV: every video block is a DC-only macroblock (one flat
//! colour per frame), so any DV decoder shows a solid colour that encodes the
//! frame's tape position; packs carry time code, recording date and time,
//! aspect and audio parameters; audio is a sine tone per scene (16-bit 48 kHz
//! stereo or 12-bit 32 kHz four-channel). Pack placement follows what we
//! observed in ffmpeg's DV output.
//!
//! The tape ([`SynthTape`]) has recordings and blank stretches and a damage
//! model: dropouts (some blocks lost for good, others that read correctly on
//! some passes), head-clog stretches that improve on replay, subcode damage,
//! and packets lost on the bus. A damaged video block is output concealed the
//! way camcorders do it: the previous frame's block with STA 2 (or STA 7 for
//! blocks that are lost for good); a damaged audio block carries error
//! samples.
//!
//! Provenance: original code. Frames use the layouts of [`crate::dif`],
//! [`crate::packs`] and [`crate::audio`] (public descriptions of IEC 61834 /
//! SMPTE 314M); pack placement is as observed in ffmpeg's DV output (black
//! box). The damage model is our own invention; its concealment codes are the
//! SMPTE 314M STA values.

use serde::{Deserialize, Serialize};

use drivesalvage_firewire::avc::TimeCode;
use drivesalvage_firewire::sim::TapeMedia;

use crate::assemble::{flat_video_body, header_block};
use crate::audio;
use crate::dif::{self, sct, System, BLOCK, PER_SEQ};
use crate::packs::{self, Aspect, AudioInfo, RecDateTime};

/// Audio recording mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    /// 16-bit 48 kHz, two channels.
    Pcm48k16,
    /// 12-bit 32 kHz, four channels (two stereo pairs).
    Pcm32k12,
}

impl AudioMode {
    pub fn rate(self) -> u32 {
        match self {
            AudioMode::Pcm48k16 => 48000,
            AudioMode::Pcm32k12 => 32000,
        }
    }
    pub fn bits(self) -> u8 {
        match self {
            AudioMode::Pcm48k16 => 16,
            AudioMode::Pcm32k12 => 12,
        }
    }
}

/// Samples per channel in frame `k` of a recording (locked audio).
pub fn samples_in_frame(sys: System, rate: u32, k: u64) -> u16 {
    let (num, den) = sys.rate();
    let cum = |k: u64| k * u64::from(rate) * u64::from(den) / u64::from(num);
    (cum(k + 1) - cum(k)) as u16
}

/// First sample of frame `k`.
pub fn first_sample(sys: System, rate: u32, k: u64) -> u64 {
    let (num, den) = sys.rate();
    k * u64::from(rate) * u64::from(den) / u64::from(num)
}

/// DC values (Y, Cr, Cb) that encode a tape position; 1600 distinct values,
/// steps far apart so a decoder's rounding does not matter.
pub fn color_for(pos: u64) -> (i16, i16, i16) {
    let p = pos % 1600;
    (
        -96 + 8 * (p % 25) as i16,
        -56 + 16 * ((p / 25) % 8) as i16,
        -56 + 16 * ((p / 200) % 8) as i16,
    )
}

/// Everything one frame carries.
#[derive(Debug, Clone)]
pub struct FrameParams {
    pub system: System,
    /// Picture colour (DC values).
    pub color: (i16, i16, i16),
    pub timecode: Option<TimeCode>,
    pub rec: Option<RecDateTime>,
    pub aspect: Aspect,
    /// None: no audio packs (blank tape).
    pub audio: Option<AudioInfo>,
    pub pair1: Vec<i16>,
    pub pair2: Vec<i16>,
    pub rec_start: bool,
}

fn vaux_control(aspect: Aspect, rec_start: bool) -> [u8; 5] {
    let disp = match aspect {
        Aspect::FourThree => 0,
        Aspect::SixteenNine => 0b010,
    };
    [
        packs::VAUX_CONTROL,
        0x3F,
        u8::from(!rec_start) << 7 | 0x48 | disp,
        0xFC,
        0xFF,
    ]
}

/// Encode a frame.
pub fn encode_frame(p: &FrameParams) -> Vec<u8> {
    let sys = p.system;
    let pal = sys == System::Pal;
    let half = sys.sequences() / 2;
    let mut f = vec![0xFFu8; sys.frame_bytes()];
    let body = flat_video_body(p.color.0, p.color.1, p.color.2);
    let tc = packs::encode_timecode(p.timecode);
    let recorded = p.timecode.is_some() || p.rec.is_some();
    for seq in 0..sys.sequences() {
        let s = seq as u8;
        for i in 0..PER_SEQ {
            let (kind, dbn) = dif::kind(i);
            let o = (seq * PER_SEQ + i) * BLOCK;
            let b = &mut f[o..o + BLOCK];
            b[..3].copy_from_slice(&dif::encode_id(kind, s, dbn));
            match kind {
                sct::HEADER => b.copy_from_slice(&header_block(sys, s)),
                sct::SUBCODE => {
                    for k in 0..6 {
                        let syb = dbn as usize * 6 + k;
                        let at = 3 + k * 8;
                        let fr = u8::from(seq < half) << 7;
                        b[at] = fr | 0x0F;
                        b[at + 1] = 0xF0 | syb as u8;
                        b[at + 2] = 0xFF;
                        let pack = match (recorded, k % 3) {
                            (false, _) => [packs::TIMECODE, 0xFF, 0xFF, 0xFF, 0xFF],
                            (true, 0) => tc,
                            (true, 1) => packs::encode_date(packs::VAUX_DATE, p.rec),
                            (true, _) => packs::encode_time(packs::VAUX_TIME, p.rec),
                        };
                        b[at + 3..at + 8].copy_from_slice(&pack);
                    }
                }
                sct::VAUX if recorded => {
                    let src = [
                        packs::VAUX_SOURCE,
                        0xFF,
                        0xFF,
                        0xC0 | u8::from(pal) << 5,
                        0xFF,
                    ];
                    let list = [
                        src,
                        vaux_control(p.aspect, p.rec_start),
                        packs::encode_date(packs::VAUX_DATE, p.rec),
                        packs::encode_time(packs::VAUX_TIME, p.rec),
                    ];
                    for (k, pk) in list.iter().enumerate() {
                        b[3 + k * 5..8 + k * 5].copy_from_slice(pk);
                        b[3 + (k + 9) * 5..8 + (k + 9) * 5].copy_from_slice(pk);
                    }
                }
                sct::AUDIO => {
                    // AAUX packs: blocks 3-6 of even sequences, 0-3 of odd.
                    let first = if seq % 2 == 0 { 3 } else { 0 };
                    let d = dbn as usize;
                    b[3..8].fill(0xFF);
                    if let Some(a) = p.audio.filter(|_| (first..first + 4).contains(&d)) {
                        let pack = match d - first {
                            0 => packs::encode_aaux_source(&a, pal, seq >= half),
                            1 => [
                                packs::AAUX_CONTROL,
                                0x1C,
                                if p.rec_start { 0x4F } else { 0xCF },
                                0xA0,
                                0xFF,
                            ],
                            2 => packs::encode_date(packs::AAUX_DATE, p.rec),
                            _ => packs::encode_time(packs::AAUX_TIME, p.rec),
                        };
                        b[3..8].copy_from_slice(&pack);
                    }
                }
                sct::VIDEO => {
                    b[3] = 0x0F;
                    b[4..].copy_from_slice(&body);
                }
                _ => {}
            }
        }
    }
    match p.audio {
        Some(a) => audio::embed(&mut f, sys, &a, &p.pair1, &p.pair2),
        None => {
            let none = AudioInfo {
                rate: 48000,
                bits: 16,
                channels: 2,
                samples: 0,
                locked: true,
            };
            audio::embed(&mut f, sys, &none, &[], &[]);
        }
    }
    f
}

/// One recording on the tape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    pub frames: u64,
    /// Time code of the first frame (frames); None continues the previous
    /// recording's time code.
    pub tc_start: Option<u32>,
    /// When the recording started.
    pub rec: Option<RecDateTime>,
    pub aspect: Aspect,
    pub audio: AudioMode,
    pub tone_hz: f64,
}

/// A stretch of tape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Segment {
    Recording(Recording),
    /// Unrecorded tape.
    Blank {
        frames: u64,
    },
}

/// Damage on the tape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum DamageKind {
    /// In each frame of the range, `video` video and `audio` audio blocks are
    /// damaged; a fraction `permanent` never reads; the others read correctly
    /// on each pass with probability `heal`.
    Dropout {
        video: u16,
        audio: u16,
        permanent: f64,
        heal: f64,
    },
    /// Every block of the range fails with probability `severity` on the first
    /// pass, multiplied by `(1 - heal)` on each later pass.
    HeadClog { severity: f64, heal: f64 },
    /// The subcode (time code) of the range is unreadable.
    Subcode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Damage {
    pub start: u64,
    pub len: u64,
    #[serde(flatten)]
    pub kind: DamageKind,
}

/// A whole tape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TapeSpec {
    pub system: System,
    #[serde(default)]
    pub hdv: bool,
    pub segments: Vec<Segment>,
    #[serde(default)]
    pub damage: Vec<Damage>,
    /// Probability that a data packet is lost on the bus.
    #[serde(default)]
    pub bus_loss: f64,
    #[serde(default)]
    pub seed: u64,
}

fn dt(y: u16, mo: u8, d: u8, h: u8, mi: u8, s: u8) -> RecDateTime {
    RecDateTime {
        year: y,
        month: mo,
        day: d,
        hour: h,
        minute: mi,
        second: s,
    }
}

impl TapeSpec {
    /// A tape of `seconds` per scene: three recordings (4:3 16-bit; 16:9
    /// 16-bit after a time code reset; 4:3 12-bit four-channel), a blank
    /// stretch between the second and third, then blank tape to the end.
    pub fn demo(system: System, seconds: u64, damaged: bool) -> TapeSpec {
        let fps = system.tc_fps() as u64;
        let n = seconds * fps;
        let rec = |frames, tc_start, rec, aspect, audio, tone_hz| {
            Segment::Recording(Recording {
                frames,
                tc_start,
                rec: Some(rec),
                aspect,
                audio,
                tone_hz,
            })
        };
        let segments = vec![
            rec(
                n,
                Some(0),
                dt(2004, 7, 14, 15, 32, 10),
                Aspect::FourThree,
                AudioMode::Pcm48k16,
                440.0,
            ),
            rec(
                n,
                None,
                dt(2004, 7, 14, 16, 5, 0),
                Aspect::FourThree,
                AudioMode::Pcm48k16,
                660.0,
            ),
            rec(
                n,
                Some(0),
                dt(2004, 8, 1, 9, 0, 0),
                Aspect::SixteenNine,
                AudioMode::Pcm48k16,
                550.0,
            ),
            Segment::Blank { frames: 2 * fps },
            rec(
                n,
                None,
                dt(2005, 1, 1, 0, 0, 5),
                Aspect::FourThree,
                AudioMode::Pcm32k12,
                1000.0,
            ),
            Segment::Blank { frames: 15 * fps },
        ];
        let damage = if damaged {
            vec![
                Damage {
                    start: n / 3,
                    len: fps,
                    kind: DamageKind::Dropout {
                        video: 40,
                        audio: 3,
                        permanent: 0.1,
                        heal: 0.6,
                    },
                },
                Damage {
                    start: n + n / 2,
                    len: fps / 2,
                    kind: DamageKind::HeadClog {
                        severity: 0.95,
                        heal: 0.7,
                    },
                },
                Damage {
                    start: 2 * n + n / 2,
                    len: 10,
                    kind: DamageKind::Subcode,
                },
            ]
        } else {
            Vec::new()
        };
        TapeSpec {
            system,
            hdv: false,
            segments,
            damage,
            bus_loss: if damaged { 0.0005 } else { 0.0 },
            seed: 7,
        }
    }

    /// A short HDV tape (transport stream of null-like packets with a counter).
    pub fn hdv(seconds: u64) -> TapeSpec {
        TapeSpec {
            system: System::Pal,
            hdv: true,
            segments: vec![Segment::Recording(Recording {
                frames: seconds * 25,
                tc_start: Some(0),
                rec: None,
                aspect: Aspect::SixteenNine,
                audio: AudioMode::Pcm48k16,
                tone_hz: 0.0,
            })],
            damage: Vec::new(),
            bus_loss: 0.0,
            seed: 1,
        }
    }

    /// A named preset: `demo`, `demo-ntsc`, `damaged`, `damaged-ntsc`,
    /// `hdv`, optionally with `:SECONDS` per scene (default 20).
    pub fn preset(name: &str) -> Option<TapeSpec> {
        let (n, secs) = match name.split_once(':') {
            Some((n, s)) => (n, s.parse().ok().filter(|&s| (1..=3600).contains(&s))?),
            None => (name, 20),
        };
        Some(match n {
            "demo" | "clean" => TapeSpec::demo(System::Pal, secs, false),
            "demo-ntsc" | "clean-ntsc" => TapeSpec::demo(System::Ntsc, secs, false),
            "damaged" => TapeSpec::demo(System::Pal, secs, true),
            "damaged-ntsc" => TapeSpec::demo(System::Ntsc, secs, true),
            "hdv" => TapeSpec::hdv(secs),
            _ => return None,
        })
    }

    pub fn len_frames(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| match s {
                Segment::Recording(r) => r.frames,
                Segment::Blank { frames } => *frames,
            })
            .sum()
    }
}

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn unit(parts: &[u64]) -> f64 {
    let mut h = 0u64;
    for &p in parts {
        h = mix(h ^ p);
    }
    (h >> 11) as f64 / (1u64 << 53) as f64
}

/// Where a tape position falls.
#[derive(Debug, Clone, Copy)]
struct Place {
    seg: usize,
    k: u64,
    tc: Option<u32>,
}

/// The synthetic tape, playable by [`drivesalvage_firewire::sim::SimBus`].
pub struct SynthTape {
    spec: TapeSpec,
    /// Per segment: (first position, time code of its first frame).
    starts: Vec<(u64, Option<u32>)>,
}

impl SynthTape {
    pub fn new(spec: TapeSpec) -> SynthTape {
        let mut starts = Vec::new();
        let mut pos = 0;
        let mut tc_next = 0u32;
        for s in &spec.segments {
            match s {
                Segment::Recording(r) => {
                    let tc = r.tc_start.unwrap_or(tc_next);
                    starts.push((pos, Some(tc)));
                    tc_next = tc + r.frames as u32;
                    pos += r.frames;
                }
                Segment::Blank { frames } => {
                    starts.push((pos, None));
                    pos += frames;
                }
            }
        }
        SynthTape { spec, starts }
    }

    pub fn spec(&self) -> &TapeSpec {
        &self.spec
    }

    fn place(&self, pos: u64) -> Option<Place> {
        let seg = self.starts.iter().rposition(|&(p, _)| p <= pos)?;
        let (p0, tc0) = self.starts[seg];
        Some(Place {
            seg,
            k: pos - p0,
            tc: tc0.map(|t| t + (pos - p0) as u32),
        })
    }

    /// The frame exactly as recorded (no damage).
    pub fn clean_frame(&self, pos: u64) -> Vec<u8> {
        let sys = self.spec.system;
        let pl = self.place(pos.min(self.len_frames().saturating_sub(1)));
        let rec = pl.and_then(|pl| match &self.spec.segments[pl.seg] {
            Segment::Recording(r) => Some((pl, r)),
            Segment::Blank { .. } => None,
        });
        let Some((pl, r)) = rec else {
            return encode_frame(&FrameParams {
                system: sys,
                color: (-40, 40, 100),
                timecode: None,
                rec: None,
                aspect: Aspect::FourThree,
                audio: None,
                pair1: Vec::new(),
                pair2: Vec::new(),
                rec_start: false,
            });
        };
        let rate = r.audio.rate();
        let n = samples_in_frame(sys, rate, pl.k);
        let s0 = first_sample(sys, rate, pl.k);
        let tone = |f: f64, amp: f64| -> Vec<i16> {
            (0..u64::from(n))
                .flat_map(|i| {
                    let t = (s0 + i) as f64 / f64::from(rate);
                    let v = (amp * (2.0 * std::f64::consts::PI * f * t).sin()) as i16;
                    [v, v / 2]
                })
                .collect()
        };
        let secs = (pl.k as f64 / sys.fps()) as i64;
        let a = AudioInfo {
            rate,
            bits: r.audio.bits(),
            channels: if r.audio.bits() == 12 { 4 } else { 2 },
            samples: n,
            locked: true,
        };
        encode_frame(&FrameParams {
            system: sys,
            color: color_for(pos),
            timecode: pl.tc.map(|t| TimeCode::from_frames(t, sys.tc_fps())),
            rec: r.rec.map(|d| RecDateTime::from_epoch(d.epoch() + secs)),
            aspect: r.aspect,
            audio: Some(a),
            pair1: tone(r.tone_hz, 8000.0),
            pair2: if a.bits == 12 {
                tone(r.tone_hz * 1.5, 4000.0)
            } else {
                Vec::new()
            },
            rec_start: pl.k == 0,
        })
    }

    /// Expected (TC, recording time) of a position, for tests.
    pub fn expected(&self, pos: u64) -> (Option<TimeCode>, Option<RecDateTime>) {
        let f = self.clean_frame(pos);
        let i = crate::frame::analyze(&f).expect("frame");
        (i.timecode, i.rec)
    }

    fn hdv_frame(&self, pos: u64) -> Vec<u8> {
        // Two TS packets per isochronous packet, ~300 per frame period.
        let mut out = Vec::with_capacity(188 * 300);
        for i in 0..300u64 {
            let n = pos * 300 + i;
            let mut p = [0xFFu8; 188];
            p[0] = 0x47;
            p[1] = 0x01;
            p[2] = 0x00;
            p[3] = 0x10 | (n % 16) as u8;
            p[4..12].copy_from_slice(&n.to_be_bytes());
            out.extend_from_slice(&p);
        }
        out
    }
}

impl TapeMedia for SynthTape {
    fn pal(&self) -> bool {
        self.spec.system == System::Pal
    }

    fn hdv(&self) -> bool {
        self.spec.hdv
    }

    fn len_frames(&self) -> u64 {
        self.spec.len_frames()
    }

    fn frame(&mut self, pos: u64, read: u32) -> Vec<u8> {
        if self.spec.hdv {
            return self.hdv_frame(pos);
        }
        let mut f = self.clean_frame(pos);
        let sys = self.spec.system;
        let seed = self.spec.seed;
        let bits = crate::frame::analyze(&f)
            .and_then(|i| i.audio)
            .map_or(16, |a| a.bits);
        let prev_body = {
            let c = color_for(pos.saturating_sub(1));
            flat_video_body(c.0, c.1, c.2)
        };
        let r = u64::from(read);
        let video_slots: Vec<usize> = (0..sys.blocks())
            .filter(|&i| dif::kind(i % PER_SEQ).0 == sct::VIDEO)
            .collect();
        let audio_slots: Vec<usize> = (0..sys.blocks())
            .filter(|&i| dif::kind(i % PER_SEQ).0 == sct::AUDIO)
            .collect();
        let mut bad: Vec<(usize, bool)> = Vec::new();
        for d in &self.spec.damage {
            if pos < d.start || pos >= d.start + d.len {
                continue;
            }
            match d.kind {
                DamageKind::Dropout {
                    video,
                    audio,
                    permanent,
                    heal,
                } => {
                    let pick = |slots: &[usize], n: u16, salt: u64| -> Vec<usize> {
                        (0..u64::from(n))
                            .map(|k| {
                                slots[(mix(seed ^ pos.wrapping_mul(31) ^ k ^ salt)
                                    % slots.len() as u64)
                                    as usize]
                            })
                            .collect()
                    };
                    for (i, s) in pick(&video_slots, video, 1)
                        .into_iter()
                        .chain(pick(&audio_slots, audio, 2))
                        .enumerate()
                    {
                        let perm = unit(&[seed, pos, s as u64, 3]) < permanent;
                        let fails = perm || unit(&[seed, pos, s as u64, r, 4, i as u64]) >= heal;
                        if fails {
                            bad.push((s, perm));
                        }
                    }
                }
                DamageKind::HeadClog { severity, heal } => {
                    let p = severity * (1.0 - heal).powi(read as i32);
                    for &s in video_slots.iter().chain(audio_slots.iter()) {
                        if unit(&[seed, pos, s as u64, r, 5]) < p {
                            bad.push((s, false));
                        }
                    }
                }
                DamageKind::Subcode => {
                    for seq in 0..sys.sequences() {
                        for k in 1..3 {
                            let o = (seq * PER_SEQ + k) * BLOCK;
                            for s in 0..6 {
                                f[o + 3 + s * 8 + 4..o + 3 + s * 8 + 8].fill(0xFF);
                            }
                        }
                    }
                }
            }
        }
        for (s, perm) in bad {
            let o = s * BLOCK;
            let b = &mut f[o..o + BLOCK];
            if dif::kind(s % PER_SEQ).0 == sct::VIDEO {
                b[3] = if perm { 0x7F } else { 0x2F };
                b[4..].copy_from_slice(&prev_body);
            } else {
                audio::mark_block_error(b, bits);
            }
        }
        f
    }

    fn time_code(&self, pos: u64) -> Option<TimeCode> {
        self.place(pos)
            .and_then(|p| p.tc)
            .map(|t| TimeCode::from_frames(t, self.spec.system.tc_fps()))
    }

    fn lost_packets(&mut self, pos: u64, read: u32) -> Vec<usize> {
        if self.spec.bus_loss <= 0.0 {
            return Vec::new();
        }
        let n = if self.spec.hdv {
            150
        } else {
            self.spec.system.blocks() / 6
        };
        (0..n)
            .filter(|&i| {
                unit(&[self.spec.seed, pos, u64::from(read), i as u64, 6]) < self.spec.bus_loss
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_frames_analyse() {
        let tape = SynthTape::new(TapeSpec::demo(System::Pal, 2, false));
        let i = crate::frame::analyze(&tape.clean_frame(0)).unwrap();
        assert_eq!(i.timecode.unwrap().to_string(), "00:00:00:00");
        assert_eq!(i.rec.unwrap().to_string(), "2004-07-14 15:32:10");
        assert_eq!(i.aspect, Some(Aspect::FourThree));
        assert!(i.rec_start);
        assert_eq!(i.audio.unwrap().samples, 1920);
        assert!(!i.damaged() && !i.blank);
        // Second recording continues the time code.
        let i = crate::frame::analyze(&tape.clean_frame(50)).unwrap();
        assert_eq!(i.timecode.unwrap().to_string(), "00:00:02:00");
        assert_eq!(i.rec.unwrap().to_string(), "2004-07-14 16:05:00");
        let i = crate::frame::analyze(&tape.clean_frame(100 + 26)).unwrap();
        assert_eq!(i.aspect, Some(Aspect::SixteenNine));
        assert_eq!(i.rec.unwrap().to_string(), "2004-08-01 09:00:01");
        let i = crate::frame::analyze(&tape.clean_frame(150 + 10)).unwrap();
        assert!(i.blank);
        let i = crate::frame::analyze(&tape.clean_frame(200 + 3)).unwrap();
        assert_eq!(i.audio.unwrap().bits, 12);
        assert_eq!(i.audio.unwrap().samples, 1280);
        let n = crate::frame::analyze(
            &SynthTape::new(TapeSpec::demo(System::Ntsc, 1, false)).clean_frame(1),
        )
        .unwrap();
        assert_eq!(n.system, System::Ntsc);
        assert!(matches!(n.audio.unwrap().samples, 1601 | 1602));
    }

    #[test]
    fn damage_heals_on_replay() {
        let mut tape = SynthTape::new(TapeSpec::demo(System::Pal, 4, true));
        let pos = 100 / 3 + 2;
        let bad = |f: &[u8]| crate::frame::analyze(f).unwrap().video_errors;
        let first = bad(&tape.frame(pos, 0));
        assert!(first > 0);
        let mut best = tape.frame(pos, 0);
        for r in 1..6 {
            let c = tape.frame(pos, r);
            crate::frame::merge(&mut best, &c, 16);
        }
        let after = bad(&best);
        assert!(
            after < first && after > 0,
            "{first} -> {after}: permanent ones stay"
        );
    }
}
