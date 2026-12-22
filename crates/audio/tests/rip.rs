// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end rips of synthetic audio CDs from the virtual audio drive
//! (`drivesalvage_vdrive::audio`), in process: bit-exact PCM after offset
//! correction, damage in every mode, metadata (MCN, ISRC, CD-TEXT, pregaps,
//! indexes, HTOA, pre-emphasis), Enhanced CDs, FLAC, AccurateRip, verify,
//! never-overwrite and cancellation.
//!
//! Provenance: our own tests; generated audio, served by the virtual audio
//! drive.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_audio::accuraterip::{encode_response, ArBlock, ArEntry};
use drivesalvage_audio::disc::{drive_info, read_disc, DiscOptions};
use drivesalvage_audio::flac::Decoder;
use drivesalvage_audio::rip::{RipMode, RipOptions};
use drivesalvage_audio::session::{rip_disc, AudioFormat, OutputOptions, RipResult};
use drivesalvage_audio::{verify, wav};
use drivesalvage_formats::cue;
use drivesalvage_transport::mock::MockTransport;
use drivesalvage_vdrive::audio::{AudioCdSpec, AudioDrive, Fault, FaultKind, TrackSpec};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "ds-audio-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A disc with everything: hidden track one audio, pregaps, extra indexes,
/// ISRCs, an MCN, CD-TEXT and a pre-emphasis track.
fn rich() -> AudioCdSpec {
    AudioCdSpec {
        tracks: vec![
            TrackSpec {
                sectors: 220,
                pregap: 40,
                isrc: Some("USRC17607839".into()),
                title: Some("One".into()),
                performer: Some("Artist A".into()),
                ..TrackSpec::default()
            },
            TrackSpec {
                sectors: 260,
                pregap: 150,
                extra_indexes: vec![100],
                isrc: Some("GBAYE0000351".into()),
                title: Some("Two/Too".into()),
                ..TrackSpec::default()
            },
            TrackSpec {
                sectors: 180,
                pregap: 75,
                pre_emphasis: true,
                silent_tail: 20,
                ..TrackSpec::default()
            },
        ],
        catalog: Some("1234567890123".into()),
        title: Some("Album".into()),
        performer: Some("Band".into()),
        seed: 7,
        data_session: None,
    }
}

/// The read report without its Q frames, for assertion messages.
fn brief(r: &drivesalvage_audio::rip::PcmReport) -> String {
    let mut r = r.clone();
    r.q.clear();
    format!("{r:?}")
}

fn plain() -> AudioCdSpec {
    AudioCdSpec::simple(3, 200, 99)
}

fn opts(mode: RipMode, offset: i32) -> RipOptions {
    RipOptions {
        mode,
        offset,
        cache_defeat: 16,
        ..RipOptions::default()
    }
}

fn out(dir: &Path, format: AudioFormat) -> OutputOptions {
    OutputOptions {
        dir: dir.to_path_buf(),
        name: "disc".into(),
        format,
        per_track: true,
        image: true,
        htoa: true,
        force: false,
        only: None,
        data_files: Vec::new(),
    }
}

fn rip_with(
    drive: AudioDrive,
    o: &RipOptions,
    oo: &OutputOptions,
    fetch: Option<drivesalvage_audio::session::Fetch<'_>>,
) -> Result<RipResult, String> {
    let mut t = MockTransport::new().with_mmc(drive);
    let d = drive_info(&mut t)?;
    let info = read_disc(&mut t, DiscOptions::default())?;
    rip_disc(&mut t, d, info, o, oo, fetch, &|| false, &mut |_| {})
}

fn drive(spec: &AudioCdSpec, offset: i32) -> AudioDrive {
    AudioDrive::with_medium(spec.medium().unwrap()).with_offset(offset)
}

/// The PCM of a WAV or FLAC file.
fn pcm_of(path: &Path) -> Vec<u8> {
    let b = fs::read(path).unwrap();
    if b.starts_with(b"fLaC") {
        let (pcm, md5_ok) = Decoder::new(&b[..]).unwrap().decode_all().unwrap();
        assert_eq!(md5_ok, Some(true), "{}", path.display());
        pcm
    } else {
        wav::read_pcm(&mut std::io::Cursor::new(b), u64::MAX).unwrap()
    }
}

/// Checks every track file and the image against the true PCM, skipping
/// `skip_start` samples at the start of the disc and `skip_end` at the end.
fn check_files(spec: &AudioCdSpec, r: &RipResult, dir: &Path, skip_start: i64, skip_end: i64) {
    let end = spec.audio_leadout() * 588;
    let cmp = |what: &str, got: &[u8], from: i64| {
        let want = spec.pcm(from, got.len() / 4);
        assert_eq!(got.len(), want.len(), "{what}: length");
        for (k, (g, w)) in got.chunks(4).zip(want.chunks(4)).enumerate() {
            let s = from + k as i64;
            if s < skip_start || s >= end - skip_end {
                continue;
            }
            assert_eq!(g, w, "{what}: sample {s} (track-relative {})", k);
        }
    };
    for t in &r.tracks {
        let f = t.file.as_ref().expect("track file");
        cmp(f, &pcm_of(&dir.join(f)), t.start * 588);
        assert_eq!(
            (t.end - t.start) * 588 * 4,
            pcm_of(&dir.join(f)).len() as i64
        );
    }
    if let Some(img) = &r.image {
        cmp(img, &pcm_of(&dir.join(img)), r.image_start * 588);
    }
}

#[test]
fn bit_exact_across_offsets_and_overread() {
    let spec = plain();
    for offset in [0i32, 6, -30, 667, -1200, 1776] {
        for overread in [false, true] {
            let tmp = TempDir::new();
            let mut d = drive(&spec, offset);
            d.overread_lead_in = overread;
            d.overread_lead_out = overread;
            let r = rip_with(
                d,
                &opts(RipMode::Burst, offset),
                &out(&tmp.0, AudioFormat::Wav),
                None,
            )
            .unwrap();
            let what = format!("offset {offset} overread {overread}");
            assert_eq!(r.status, "ok", "{what}: {:?}", r.tracks);
            let (ps, pe) = (r.read.padded_start as i64, r.read.padded_end as i64);
            if overread || offset == 0 {
                assert_eq!((ps, pe), (0, 0), "{what}");
            } else if offset < 0 {
                assert_eq!((ps, pe), (i64::from(-offset), 0), "{what}");
                assert!(
                    r.notes.iter().any(|n| n.contains("silence")),
                    "{what}: {:?}",
                    r.notes
                );
            } else {
                assert_eq!((ps, pe), (0, i64::from(offset)), "{what}");
            }
            // Padded samples are silence; the rest is exact.
            check_files(&spec, &r, &tmp.0, ps, pe);
            if ps > 0 {
                let first = pcm_of(&tmp.0.join(r.tracks[0].file.as_ref().unwrap()));
                assert!(first[..ps as usize * 4].iter().all(|&b| b == 0));
            }
        }
    }
}

#[test]
fn metadata_htoa_and_cue_sheets() {
    let spec = rich();
    let tmp = TempDir::new();
    let r = rip_with(
        drive(&spec, 48),
        &opts(RipMode::TestCopy, 48),
        &out(&tmp.0, AudioFormat::Wav),
        None,
    )
    .unwrap();
    assert_eq!(r.status, "ok", "{:?} {}", r.tracks, brief(&r.read));
    let d = &r.disc;
    assert_eq!(d.mcn.as_deref(), Some("1234567890123"));
    assert_eq!(d.title.as_deref(), Some("Album"));
    assert_eq!(d.performer.as_deref(), Some("Band"));
    assert_eq!(d.htoa_sectors, 40);
    let regions = spec.regions();
    for (k, t) in d.tracks.iter().enumerate() {
        assert_eq!(t.start, regions[k].1, "track {} start", t.number);
    }
    assert_eq!(d.tracks[0].isrc.as_deref(), Some("USRC17607839"));
    assert_eq!(d.tracks[1].isrc.as_deref(), Some("GBAYE0000351"));
    assert_eq!(d.tracks[2].isrc, None);
    assert_eq!(d.tracks[1].title.as_deref(), Some("Two/Too"));
    assert_eq!(d.tracks[1].pregap_start, Some(regions[1].0));
    assert_eq!(d.tracks[2].pregap_start, Some(regions[2].0));
    assert_eq!(d.tracks[1].indexes, vec![(2, regions[1].1 + 100)]);
    assert!(d.tracks[2].pre_emphasis && !d.tracks[1].pre_emphasis);
    // Test and copy CRCs agree.
    for t in &r.tracks {
        assert_eq!(t.test_crc.as_ref(), Some(&t.copy_crc));
    }
    // HTOA is not silent: written to its own file, exact.
    let h = r.htoa.as_ref().unwrap();
    assert!(!h.silent);
    let hf = h.file.as_ref().unwrap();
    assert_eq!(pcm_of(&tmp.0.join(hf)), spec.pcm(0, 40 * 588));
    check_files(&spec, &r, &tmp.0, 0, 48);
    // File names come from CD-TEXT, sanitized.
    assert_eq!(r.tracks[1].file.as_deref(), Some("02 - Two_Too.wav"));
    assert!(r.tracks[2].peak_percent > 0.0);

    // The image cue sheet.
    let text = fs::read_to_string(tmp.0.join("disc.cue")).unwrap();
    for want in [
        "CATALOG 1234567890123",
        "TITLE \"Album\"",
        "PERFORMER \"Band\"",
        "ISRC USRC17607839",
        "FLAGS PRE",
        "FILE \"disc.wav\" WAVE",
    ] {
        assert!(text.contains(want), "{want} missing:\n{text}");
    }
    let sheet = cue::parse(&text, "disc.cue").unwrap();
    let idx = |t: usize| -> Vec<(u8, u32)> {
        sheet.tracks[t]
            .indexes
            .iter()
            .map(|i| (i.number, i.frames))
            .collect()
    };
    assert_eq!(idx(0), vec![(0, 0), (1, 40)]);
    let r1 = regions[1];
    assert_eq!(
        idx(1),
        vec![(0, r1.0 as u32), (1, r1.1 as u32), (2, r1.1 as u32 + 100)]
    );
    // The per-track cue sheet: gaps appended to the previous track, HTOA as
    // track 1 index 00 in its own file.
    let text = fs::read_to_string(tmp.0.join("disc (tracks).cue")).unwrap();
    let sheet = cue::parse(&text, "t.cue").unwrap();
    assert_eq!(sheet.files[0].name, "00 - Hidden track one audio.wav");
    assert_eq!(sheet.tracks[0].indexes[0].number, 0);
    assert_eq!(sheet.tracks[0].indexes[1].frames, 0);
    // Track 2 index 00 lies in track 1's file, at its pregap offset.
    let t2 = &sheet.tracks[1];
    assert_eq!(t2.indexes[0].number, 0);
    assert_eq!(sheet.files[t2.indexes[0].file].name, "01 - One.wav");
    assert_eq!(i64::from(t2.indexes[0].frames), r1.0 - regions[0].1);
    assert_eq!(t2.indexes[2].frames, 100);
    // Log and JSON exist and say what happened.
    let log = fs::read_to_string(tmp.0.join("disc.log")).unwrap();
    assert!(log.contains("Read offset:      +48 samples"), "{log}");
    assert!(log.contains("Catalog (MCN):    1234567890123"));
    assert!(log.contains("no errors detected"));
    let json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(tmp.0.join("disc.json")).unwrap()).unwrap();
    assert_eq!(json["status"], "ok");
    // No temporary files are left.
    for e in fs::read_dir(&tmp.0).unwrap() {
        let n = e.unwrap().file_name().into_string().unwrap();
        assert!(!n.starts_with('.'), "left over: {n}");
    }
}

fn fault(lba: i64, kind: FaultKind) -> Fault {
    Fault {
        lba,
        bytes: 100..140,
        kind,
    }
}

#[test]
fn damage_in_each_mode() {
    let spec = plain();
    // Transient C2 errors: paranoid re-reads until clean, exact output.
    let tmp = TempDir::new();
    let d = drive(&spec, 0)
        .with_fault(fault(50, FaultKind::Transient { reads: 3 }))
        .with_fault(fault(400, FaultKind::Unreadable { reads: 3 }));
    let r = rip_with(
        d,
        &opts(RipMode::Paranoid, 0),
        &out(&tmp.0, AudioFormat::Wav),
        None,
    )
    .unwrap();
    assert_eq!(r.status, "ok", "{}", brief(&r.read));
    assert!(
        r.read.c2_sectors >= 1 && r.read.settled_sectors >= 1,
        "{}",
        brief(&r.read)
    );
    assert!(r.read.read_commands > 100, "{}", brief(&r.read));
    check_files(&spec, &r, &tmp.0, 0, 0);

    // Silent corruption (no C2) of the test pass: test & copy reports it.
    let tmp = TempDir::new();
    let d = drive(&spec, 0).with_fault(fault(300, FaultKind::Silent { reads: 1 }));
    let r = rip_with(
        d,
        &opts(RipMode::TestCopy, 0),
        &out(&tmp.0, AudioFormat::Wav),
        None,
    )
    .unwrap();
    assert_eq!(r.status, "suspicious");
    assert!(r.read.mismatched_sectors >= 1);
    let bad: Vec<_> = r.tracks.iter().filter(|t| t.status != "ok").collect();
    assert_eq!(bad.len(), 1);
    assert_ne!(bad[0].test_crc.as_ref(), Some(&bad[0].copy_crc));
    // The copy pass was clean: the files are right.
    check_files(&spec, &r, &tmp.0, 0, 0);

    // Paranoid settles the same silent damage by re-reading.
    let tmp = TempDir::new();
    let d = drive(&spec, 0).with_fault(fault(300, FaultKind::Silent { reads: 1 }));
    let r = rip_with(
        d,
        &opts(RipMode::Paranoid, 0),
        &out(&tmp.0, AudioFormat::Wav),
        None,
    )
    .unwrap();
    assert_eq!(r.status, "ok", "{}", brief(&r.read));
    check_files(&spec, &r, &tmp.0, 0, 0);

    // Burst with C2: damage is counted and reported, not hidden.
    let tmp = TempDir::new();
    let d = drive(&spec, 0).with_fault(fault(120, FaultKind::Transient { reads: 1 }));
    let r = rip_with(
        d,
        &opts(RipMode::Burst, 0),
        &out(&tmp.0, AudioFormat::Wav),
        None,
    )
    .unwrap();
    assert_eq!(r.status, "suspicious");
    assert_eq!(r.read.c2_sectors, 1);
    let s = &r.tracks[0].suspicious;
    assert_eq!(s.len(), 1, "{s:?}");
    // Sector 120, bytes 100..140: samples 25..35 of it.
    assert_eq!(s[0].from, drivesalvage_audio::session::time(120 * 588 + 25));

    // Flaky bytes flagged by C2 (never a clean read) and a sector that never
    // reads: the vote recovers the flaky sector exactly from the unflagged
    // bytes; the unreadable one is reported with its track-relative time.
    let tmp = TempDir::new();
    let d = drive(&spec, 0)
        .with_fault(fault(250, FaultKind::Flaky))
        .with_fault(fault(500, FaultKind::Unreadable { reads: 1000 }));
    let mut o = opts(RipMode::Paranoid, 0);
    o.max_reads = 6;
    let r = rip_with(d, &o, &out(&tmp.0, AudioFormat::Wav), None).unwrap();
    assert_eq!(r.status, "suspicious");
    assert_eq!(r.read.failed_sectors, 1, "{}", brief(&r.read));
    assert_eq!(r.read.voted_sectors, 1, "{}", brief(&r.read));
    let susp: Vec<_> = r.tracks.iter().flat_map(|t| t.suspicious.iter()).collect();
    assert_eq!(susp.len(), 1, "{susp:?}");
    assert_eq!(susp[0].reason, "unreadable");
    // Sector 500 lies in track 2's file (index 01 at 350, up to 700).
    let t = r.tracks.iter().find(|t| !t.suspicious.is_empty()).unwrap();
    assert_eq!(
        susp[0].from,
        drivesalvage_audio::session::time((500 - t.start) * 588)
    );
    let log = fs::read_to_string(tmp.0.join("disc.log")).unwrap();
    assert!(log.contains("Suspicious:"), "{log}");
    // Everything but sector 500 is exact, the voted sector included.
    let img = pcm_of(&tmp.0.join("disc.wav"));
    let want = spec.pcm(0, img.len() / 4);
    for lba in 0..(img.len() / 2352) {
        if lba == 500 {
            assert!(img[lba * 2352..(lba + 1) * 2352].iter().all(|&b| b == 0));
            continue;
        }
        let rg = lba * 2352..(lba + 1) * 2352;
        assert_eq!(&img[rg.clone()], &want[rg], "sector {lba}");
    }

    // The same flaky sector on a drive without C2: no read agrees, the vote
    // cannot be confident, and the positions are reported.
    let tmp = TempDir::new();
    let mut d = drive(&spec, 0).with_fault(fault(250, FaultKind::Flaky));
    d.c2 = false;
    let r = rip_with(d, &o, &out(&tmp.0, AudioFormat::Wav), None).unwrap();
    assert_eq!(r.status, "suspicious", "{}", brief(&r.read));
    let susp: Vec<_> = r.tracks.iter().flat_map(|t| t.suspicious.iter()).collect();
    assert!(!susp.is_empty());
    assert!(
        susp.iter().all(|s| s.reason.contains("reads disagree")),
        "{susp:?}"
    );
    // Only samples within the damaged bytes (25..35 of sector 250).
    let n: i64 = susp.iter().map(|s| s.samples).sum();
    assert!(n <= 10, "{susp:?}");
}

#[test]
fn enhanced_cd_rips_the_audio_session() {
    let mut spec = plain();
    spec.data_session = Some(300);
    let tmp = TempDir::new();
    let r = rip_with(
        drive(&spec, 0),
        &opts(RipMode::Burst, 0),
        &out(&tmp.0, AudioFormat::Wav),
        None,
    )
    .unwrap();
    assert_eq!(r.status, "ok");
    assert!(r.disc.has_data());
    assert_eq!(r.disc.sessions, 2);
    assert_eq!(r.tracks.len(), 3);
    assert_eq!(r.disc.tracks[3].session, 2);
    assert!(!r.disc.tracks[3].audio);
    // The last audio track ends at the audio session's lead-out.
    assert_eq!(r.tracks[2].end, spec.audio_leadout());
    // AccurateRip counts the data track.
    assert_eq!(r.accuraterip.id.tracks, 4);
    check_files(&spec, &r, &tmp.0, 0, 0);
}

#[test]
fn flac_output_and_verify() {
    let spec = rich();
    let tmp = TempDir::new();
    let r = rip_with(
        drive(&spec, -6),
        &opts(RipMode::Burst, -6),
        &out(&tmp.0, AudioFormat::Flac),
        None,
    )
    .unwrap();
    assert_eq!(r.status, "ok");
    check_files(&spec, &r, &tmp.0, 6, 0);
    let f = tmp.0.join(r.tracks[0].file.as_ref().unwrap());
    let b = fs::read(&f).unwrap();
    let dec = Decoder::new(&b[..]).unwrap();
    let tags = dec.tags().to_vec();
    for (k, v) in [
        ("TITLE", "One"),
        ("ARTIST", "Artist A"),
        ("ALBUM", "Album"),
        ("TRACKNUMBER", "1"),
        ("TRACKTOTAL", "3"),
        ("ISRC", "USRC17607839"),
    ] {
        assert!(
            tags.iter().any(|(a, b)| a == k && b == v),
            "{k}={v} in {tags:?}"
        );
    }
    // verify recomputes the CRCs.
    let v = verify::verify(&tmp.0.join("disc.json"), None).unwrap();
    assert!(v.ok, "{v:?}");
    assert_eq!(v.checked.len(), 5); // HTOA, 3 tracks, image
    for (c, t) in v.checked[1..4].iter().zip(&r.tracks) {
        assert_eq!(c.accuraterip_v1, t.accuraterip_v1);
        assert_eq!(c.accuraterip_v2, t.accuraterip_v2);
    }
    // A damaged file fails.
    let mut pcm = pcm_of(&f);
    pcm[5000] ^= 1;
    let mut w = std::io::Cursor::new(Vec::new());
    let mut e = drivesalvage_audio::flac::Encoder::new(&mut w, "x", &[]).unwrap();
    e.write_pcm(&pcm).unwrap();
    e.finish().unwrap();
    fs::write(&f, w.into_inner()).unwrap();
    let v = verify::verify(&tmp.0.join("disc.json"), None).unwrap();
    assert!(!v.ok);
    assert_eq!(v.checked.iter().filter(|c| !c.ok).count(), 1);
}

#[test]
fn accuraterip_lookup_matches() {
    let spec = plain();
    let o = opts(RipMode::Burst, 0);
    // First rip without lookup to learn the checksums.
    let tmp = TempDir::new();
    let r = rip_with(drive(&spec, 0), &o, &out(&tmp.0, AudioFormat::Wav), None).unwrap();
    assert!(!r.accuraterip.looked_up);
    let id = r.accuraterip.id;
    let hexv = |s: &Option<String>| u32::from_str_radix(s.as_deref().unwrap(), 16).unwrap();
    let entries = |v2: bool| -> Vec<ArEntry> {
        r.tracks
            .iter()
            .map(|t| ArEntry {
                confidence: if v2 { 7 } else { 3 },
                crc: hexv(if v2 {
                    &t.accuraterip_v2
                } else {
                    &t.accuraterip_v1
                }),
                crc450: 0,
            })
            .collect()
    };
    let body = encode_response(&[
        ArBlock {
            tracks: id.tracks,
            id1: id.id1,
            id2: id.id2,
            cddb: id.cddb,
            entries: entries(false),
        },
        ArBlock {
            tracks: id.tracks,
            id1: id.id1,
            id2: id.id2,
            cddb: id.cddb,
            entries: entries(true),
        },
    ]);
    // Served by a local HTTP server; nothing leaves the machine.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let served = body.clone();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut s, _) = listener.accept().unwrap();
        let mut req = [0u8; 2048];
        let n = s.read(&mut req).unwrap();
        let line = String::from_utf8_lossy(&req[..n])
            .lines()
            .next()
            .unwrap()
            .to_string();
        write!(
            s,
            "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n",
            served.len()
        )
        .unwrap();
        s.write_all(&served).unwrap();
        line
    });
    let expected_path = format!(
        "/accuraterip/{}",
        id.url().split("/accuraterip/").nth(1).unwrap()
    );
    let fetch = move |url: &str| -> Result<Option<Vec<u8>>, String> {
        let path = url.split("/accuraterip/").nth(1).unwrap();
        drivesalvage_audio::accuraterip_fetch(
            &format!("http://127.0.0.1:{port}/accuraterip/{path}"),
            std::time::Duration::from_secs(10),
        )
    };
    let tmp2 = TempDir::new();
    let r2 = rip_with(
        drive(&spec, 0),
        &o,
        &out(&tmp2.0, AudioFormat::Wav),
        Some(&fetch),
    )
    .unwrap();
    let line = server.join().unwrap();
    // The shared client (drivesalvage-net) speaks HTTP/1.1.
    assert_eq!(line, format!("GET {expected_path} HTTP/1.1"));
    assert!(
        r2.accuraterip.looked_up && r2.accuraterip.found,
        "{:?}",
        r2.accuraterip
    );
    for t in &r2.tracks {
        let m = t.accuraterip.as_ref().unwrap();
        assert_eq!(m.confidence(), Some(7), "{m:?}");
    }
    let log = fs::read_to_string(tmp2.0.join("disc.log")).unwrap();
    assert!(log.contains("3 of 3 tracks accurately ripped"), "{log}");
    // Not in the database.
    let none = |_: &str| -> Result<Option<Vec<u8>>, String> { Ok(None) };
    let tmp3 = TempDir::new();
    let r3 = rip_with(
        drive(&spec, 0),
        &o,
        &out(&tmp3.0, AudioFormat::Wav),
        Some(&none),
    )
    .unwrap();
    assert!(r3.accuraterip.looked_up && !r3.accuraterip.found);
}

#[test]
fn never_overwrites_and_stops_cleanly() {
    let spec = plain();
    let tmp = TempDir::new();
    let o = opts(RipMode::Burst, 0);
    rip_with(drive(&spec, 0), &o, &out(&tmp.0, AudioFormat::Wav), None).unwrap();
    let before = fs::read(tmp.0.join("disc.log")).unwrap();
    let e = rip_with(drive(&spec, 0), &o, &out(&tmp.0, AudioFormat::Wav), None).unwrap_err();
    assert!(e.contains("exists"), "{e}");
    assert_eq!(fs::read(tmp.0.join("disc.log")).unwrap(), before);
    let mut oo = out(&tmp.0, AudioFormat::Wav);
    oo.force = true;
    rip_with(drive(&spec, 0), &o, &oo, None).unwrap();

    // Cancelled: nothing is written.
    let tmp = TempDir::new();
    let mut t = MockTransport::new().with_mmc(drive(&spec, 0));
    let d = drive_info(&mut t).unwrap();
    let info = read_disc(&mut t, DiscOptions::default()).unwrap();
    let calls = std::cell::Cell::new(0u32);
    let stop = || {
        calls.set(calls.get() + 1);
        calls.get() > 3
    };
    let r = rip_disc(
        &mut t,
        d,
        info,
        &o,
        &out(&tmp.0, AudioFormat::Wav),
        None,
        &stop,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(r.status, "stopped");
    assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), 0);

    // Only some tracks.
    let tmp = TempDir::new();
    let mut oo = out(&tmp.0, AudioFormat::Wav);
    oo.only = Some(vec![2]);
    oo.image = false;
    let r = rip_with(drive(&spec, 0), &o, &oo, None).unwrap();
    assert_eq!(r.tracks.iter().filter(|t| t.file.is_some()).count(), 1);
    assert!(tmp.0.join("02 - Track 02.wav").exists());
    assert!(!tmp.0.join("01 - Track 01.wav").exists());
}

#[test]
fn drive_without_c2_still_rips() {
    let spec = plain();
    let tmp = TempDir::new();
    let mut d = drive(&spec, 0).with_fault(fault(60, FaultKind::Silent { reads: 1 }));
    d.c2 = false;
    let r = rip_with(
        d,
        &opts(RipMode::Paranoid, 0),
        &out(&tmp.0, AudioFormat::Wav),
        None,
    )
    .unwrap();
    assert!(!r.read.c2_used);
    assert_eq!(r.status, "ok", "{}", brief(&r.read));
    check_files(&spec, &r, &tmp.0, 0, 0);
}
