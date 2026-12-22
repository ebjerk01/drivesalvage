// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end tests: images are built in code (the repository holds no image
//! fixtures), converted through files in a temporary directory, and compared byte
//! for byte.
//!
//! Provenance: our own tests; generated images only.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_cdsector::synth::{random_sector, Rng};
use drivesalvage_cdsector::{analyze, Integrity, Mode};
use drivesalvage_formats::{
    ccd, convert, inspect, open, subq, ConvertOptions, ConvertReport, Format, FormatError,
    LossKind, Target,
};

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "ds-formats-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    fn p(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const S: usize = 2352;

fn raw_track(rng: &mut Rng, mode: Mode, first: i32, n: i32) -> Vec<u8> {
    (first..first + n)
        .flat_map(|lba| random_sector(rng, mode, lba))
        .collect()
}

fn noise(rng: &mut Rng, n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    rng.fill(&mut v);
    v
}

fn kinds(r: &ConvertReport) -> Vec<LossKind> {
    r.losses.iter().map(|l| l.kind).collect()
}

fn to(t: Target) -> ConvertOptions {
    ConvertOptions {
        target: Some(t),
        ..ConvertOptions::default()
    }
}

fn def() -> ConvertOptions {
    ConvertOptions::default()
}

fn read(p: &Path) -> Vec<u8> {
    fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

const MIXED_CUE: &str = "CATALOG 1234567890123\r\nTITLE \"Mixed\"\r\n\
    FILE \"mixed (Track 01).bin\" BINARY\r\n  TRACK 01 MODE1/2352\r\n    INDEX 01 00:00:00\r\n\
    FILE \"mixed (Track 02).bin\" BINARY\r\n  TRACK 02 AUDIO\r\n    FLAGS DCP\r\n\
    \x20   ISRC USABC9912345\r\n    INDEX 00 00:00:00\r\n    INDEX 01 00:02:00\r\n\
    FILE \"mixed (Track 03).bin\" BINARY\r\n  TRACK 03 AUDIO\r\n    TITLE \"Three\"\r\n\
    \x20   PREGAP 00:01:00\r\n    INDEX 01 00:00:00\r\n";

/// A mixed-mode disc: Mode 1 data (LBA 0..300), audio with a stored 2 s pregap
/// (300..650, index 01 at 450), audio with a 1 s unstored pregap (650..825, index
/// 01 at 725). Returns the cue path and the three track files' contents.
fn mixed(tmp: &Tmp) -> (PathBuf, Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut rng = Rng::new(7);
    let t1 = raw_track(&mut rng, Mode::Mode1, 0, 300);
    let t2 = noise(&mut rng, 350 * S);
    let t3 = noise(&mut rng, 100 * S);
    fs::write(tmp.p("mixed (Track 01).bin"), &t1).unwrap();
    fs::write(tmp.p("mixed (Track 02).bin"), &t2).unwrap();
    fs::write(tmp.p("mixed (Track 03).bin"), &t3).unwrap();
    let cue = tmp.p("mixed.cue");
    fs::write(&cue, MIXED_CUE).unwrap();
    (cue, t1, t2, t3)
}

#[test]
fn mixed_mode_cue_to_ccd_and_back() {
    let tmp = Tmp::new("mixed");
    let (cue, t1, t2, t3) = mixed(&tmp);
    let img = open(&cue).unwrap();
    assert_eq!(img.format, Format::Cue);
    assert_eq!(img.layout.leadout(), 825);

    let r = convert(&img, &tmp.p("out.ccd"), &def()).unwrap();
    let k = kinds(&r);
    for want in [
        LossKind::SubchannelGenerated,
        LossKind::GapsGenerated,
        LossKind::TocSynthesized,
        LossKind::MetadataDropped,
    ] {
        assert!(k.contains(&want), "{want:?} missing from {:?}", r.losses);
    }
    assert!(!r.lossless);
    assert_eq!(r.sectors, 825);
    let gaps = r
        .losses
        .iter()
        .find(|l| l.kind == LossKind::GapsGenerated)
        .unwrap();
    assert!(gaps.detail.starts_with("75 "), "{}", gaps.detail);

    let imgb = read(&tmp.p("out.img"));
    assert_eq!(imgb.len(), 825 * S);
    assert_eq!(&imgb[..300 * S], &t1[..]);
    assert_eq!(&imgb[300 * S..650 * S], &t2[..]);
    assert!(imgb[650 * S..725 * S].iter().all(|&b| b == 0));
    assert_eq!(&imgb[725 * S..], &t3[..]);

    // Generated subchannel: valid Q everywhere, P in the pregaps.
    let sub = read(&tmp.p("out.sub"));
    assert_eq!(sub.len(), 825 * 96);
    for lba in 0..825usize {
        let s: [u8; 96] = sub[lba * 96..lba * 96 + 96].try_into().unwrap();
        let q = subq::q_of(&s);
        assert!(subq::q_crc_ok(&q), "Q CRC at {lba}");
        assert_eq!(subq::q_absolute_lba(&q), Some(lba as i64));
        let pregap = (300..450).contains(&lba) || (650..725).contains(&lba);
        assert_eq!(s[0], if pregap { 0xFF } else { 0 }, "P at {lba}");
        let (track, control) = match lba {
            0..=299 => (0x01, 0x4),
            300..=649 => (0x02, 0x2),
            _ => (0x03, 0x0),
        };
        assert_eq!(q[0], (control << 4) | 1, "control at {lba}");
        assert_eq!(q[1], track);
        assert_eq!(q[2], u8::from(!pregap), "index at {lba}");
    }

    let back = open(&tmp.p("out.ccd")).unwrap();
    assert_eq!(back.format, Format::Ccd);
    let l = &back.layout;
    assert_eq!(l.tracks.len(), 3);
    assert_eq!(l.tracks[1].start(), 450);
    assert_eq!(l.tracks[1].index(0), Some(300));
    assert!(l.tracks[1].flags.dcp);
    assert_eq!(l.tracks[1].isrc.as_deref(), Some("USABC9912345"));
    assert_eq!(l.tracks[2].index(0), Some(650));
    assert_eq!(l.catalog.as_deref(), Some("1234567890123"));

    let rep = inspect(&back, true).unwrap();
    assert!(!rep.has_problems());
    let v = rep.verify.unwrap();
    assert_eq!(v[0].verified, 300);
    assert_eq!(v[0].modes.get("mode1"), Some(&300));
    assert_eq!((v[1].audio, v[2].audio), (350, 175));
    for t in &v {
        let s = t.sub.as_ref().unwrap();
        assert_eq!((s.q_crc_bad, s.q_position_mismatch), (0, 0));
    }

    // CCD -> CUE: the main channel survives byte for byte; only the .sub goes.
    let r2 = convert(&back, &tmp.p("again.cue"), &def()).unwrap();
    assert_eq!(
        kinds(&r2),
        vec![LossKind::SubchannelDropped],
        "{:?}",
        r2.losses
    );
    assert_eq!(read(&tmp.p("again.bin")), imgb);
    let again = open(&tmp.p("again.cue")).unwrap();
    assert_eq!(again.layout.tracks, back.layout.tracks);
    assert_eq!(again.layout.catalog, back.layout.catalog);
}

#[test]
fn cue_copy_is_lossless_single_and_multi_bin() {
    let tmp = Tmp::new("cuecopy");
    let (cue, t1, t2, t3) = mixed(&tmp);
    let img = open(&cue).unwrap();
    let r = convert(&img, &tmp.p("single.cue"), &def()).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    assert_eq!(r.outputs.len(), 2);
    assert_eq!(
        read(&tmp.p("single.bin")),
        [&t1[..], &t2[..], &t3[..]].concat()
    );
    let single = open(&tmp.p("single.cue")).unwrap();
    assert_eq!(single.layout.tracks, img.layout.tracks);
    assert_eq!(single.layout.cdtext, img.layout.cdtext);
    let text = fs::read_to_string(tmp.p("single.cue")).unwrap();
    assert!(text.contains("PREGAP 00:01:00\r\n"), "{text}");
    assert!(text.contains("INDEX 01 00:06:00\r\n"), "{text}");

    let multi = ConvertOptions {
        multi_bin: true,
        ..def()
    };
    let r = convert(&single, &tmp.p("multi.cue"), &multi).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    assert_eq!(read(&tmp.p("multi (Track 01).bin")), t1);
    assert_eq!(read(&tmp.p("multi (Track 02).bin")), t2);
    assert_eq!(read(&tmp.p("multi (Track 03).bin")), t3);
    let m = open(&tmp.p("multi.cue")).unwrap();
    assert_eq!(m.layout.tracks, img.layout.tracks);
}

#[test]
fn ccd_copy_is_lossless() {
    let tmp = Tmp::new("ccdcopy");
    let (cue, ..) = mixed(&tmp);
    convert(&open(&cue).unwrap(), &tmp.p("a.ccd"), &def()).unwrap();
    let a = open(&tmp.p("a.ccd")).unwrap();
    let r = convert(&a, &tmp.p("b.ccd"), &def()).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    for ext in ["ccd", "img", "sub"] {
        assert_eq!(
            read(&tmp.p(&format!("a.{ext}"))),
            read(&tmp.p(&format!("b.{ext}"))),
            "{ext}"
        );
    }
}

#[test]
fn iso_round_trips() {
    let tmp = Tmp::new("iso");
    let mut rng = Rng::new(11);
    let iso = noise(&mut rng, 300 * 2048);
    fs::write(tmp.p("a.iso"), &iso).unwrap();
    let img = open(&tmp.p("a.iso")).unwrap();
    assert_eq!(img.format, Format::Iso);

    // ISO -> BIN/CUE: Mode 1/2352 with generated sync, header, EDC and ECC.
    let r = convert(&img, &tmp.p("b.cue"), &def()).unwrap();
    assert_eq!(
        kinds(&r),
        vec![LossKind::RawFieldsGenerated],
        "{:?}",
        r.losses
    );
    let bin = read(&tmp.p("b.bin"));
    assert_eq!(bin.len(), 300 * S);
    for (lba, s) in bin.as_chunks::<S>().0.iter().enumerate() {
        let info = analyze(s);
        assert_eq!(info.mode, Some(Mode::Mode1));
        assert_eq!(info.integrity, Integrity::Verified);
        assert_eq!(info.msf.unwrap().to_lba(), lba as i32);
        assert_eq!(&s[16..2064], &iso[lba * 2048..(lba + 1) * 2048]);
    }
    let cue_text = fs::read_to_string(tmp.p("b.cue")).unwrap();
    assert!(cue_text.contains("TRACK 01 MODE1/2352"), "{cue_text}");

    // BIN/CUE -> ISO: byte-identical, every sector verified.
    let r = convert(&open(&tmp.p("b.cue")).unwrap(), &tmp.p("c.iso"), &def()).unwrap();
    assert_eq!(
        kinds(&r),
        vec![LossKind::RawFieldsDropped],
        "{:?}",
        r.losses
    );
    assert_eq!(r.damaged.count, 0);
    assert_eq!(read(&tmp.p("c.iso")), iso);

    // ISO -> ISO copy.
    let r = convert(&img, &tmp.p("d.iso"), &def()).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    assert_eq!(read(&tmp.p("d.iso")), iso);

    // ISO -> CCD -> ISO.
    let r = convert(&img, &tmp.p("e.ccd"), &def()).unwrap();
    let k = kinds(&r);
    assert!(
        k.contains(&LossKind::RawFieldsGenerated) && k.contains(&LossKind::SubchannelGenerated)
    );
    convert(&open(&tmp.p("e.ccd")).unwrap(), &tmp.p("f.iso"), &def()).unwrap();
    assert_eq!(read(&tmp.p("f.iso")), iso);
    // A raw file named .iso is recognised as raw.
    fs::copy(tmp.p("b.bin"), tmp.p("raw.iso")).unwrap();
    let raw = open(&tmp.p("raw.iso")).unwrap();
    assert_eq!(raw.format, Format::Bin);
    assert_eq!(
        raw.layout.tracks[0].format,
        drivesalvage_formats::SectorFormat::Raw2352
    );
}

#[test]
fn damaged_sectors_are_reported_not_silently_converted() {
    let tmp = Tmp::new("damage");
    let mut rng = Rng::new(3);
    let iso = noise(&mut rng, 64 * 2048);
    fs::write(tmp.p("a.iso"), &iso).unwrap();
    convert(&open(&tmp.p("a.iso")).unwrap(), &tmp.p("b.cue"), &def()).unwrap();
    let clean = read(&tmp.p("b.bin"));
    let mut bin = clean.clone();
    bin[10 * S + 100] ^= 0x55; // one byte: repairable
    for b in &mut bin[20 * S + 200..20 * S + 400] {
        *b ^= 0xA5; // a burst: beyond the ECC
    }
    let garbage = noise(&mut rng, S);
    bin[30 * S..31 * S].copy_from_slice(&garbage); // not a data sector at all
    fs::write(tmp.p("b.bin"), &bin).unwrap();
    let img = open(&tmp.p("b.cue")).unwrap();

    let rep = inspect(&img, true).unwrap();
    assert!(rep.has_problems());
    let v = &rep.verify.as_ref().unwrap()[0];
    assert_eq!((v.verified, v.damaged, v.not_data), (61, 2, 1));
    assert_eq!(v.bad_lbas, vec![10, 20, 30]);

    let r = convert(&img, &tmp.p("c.iso"), &def()).unwrap();
    assert_eq!(r.damaged.lbas, vec![10, 20, 30]);
    assert!(r.has_bad_sectors());
    assert!(kinds(&r).contains(&LossKind::DamagedSectors));
    let c = read(&tmp.p("c.iso"));
    for lba in (0..64).filter(|l| ![10, 20, 30].contains(l)) {
        assert_eq!(
            &c[lba * 2048..(lba + 1) * 2048],
            &iso[lba * 2048..(lba + 1) * 2048]
        );
    }

    let repair = ConvertOptions {
        repair: true,
        ..def()
    };
    let r = convert(&img, &tmp.p("d.iso"), &repair).unwrap();
    assert_eq!(r.repaired.lbas, vec![10]);
    assert_eq!(r.damaged.lbas, vec![20, 30]);
    let k = kinds(&r);
    assert!(k.contains(&LossKind::SectorsRepaired) && k.contains(&LossKind::DamagedSectors));
    let d = read(&tmp.p("d.iso"));
    assert_eq!(&d[10 * 2048..11 * 2048], &iso[10 * 2048..11 * 2048]);

    // A raw copy keeps the input as it is; with --repair it repairs and reports.
    let r = convert(&img, &tmp.p("e.cue"), &def()).unwrap();
    assert!(r.lossless);
    assert_eq!(read(&tmp.p("e.bin")), bin);
    let r = convert(&img, &tmp.p("f.cue"), &repair).unwrap();
    assert_eq!(r.repaired.lbas, vec![10]);
    assert_eq!(r.damaged.lbas, vec![20, 30]);
    assert_eq!(
        &read(&tmp.p("f.bin"))[10 * S..11 * S],
        &clean[10 * S..11 * S]
    );
    // The input was never touched.
    assert_eq!(read(&tmp.p("b.bin")), bin);
}

#[test]
fn mode2_tracks_and_iso() {
    let tmp = Tmp::new("mode2");
    let mut rng = Rng::new(5);
    let form2 = raw_track(&mut rng, Mode::Mode2Form2, 0, 20);
    fs::write(tmp.p("f2.bin"), &form2).unwrap();
    fs::write(
        tmp.p("f2.cue"),
        "FILE \"f2.bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    let img = open(&tmp.p("f2.cue")).unwrap();
    assert_eq!(
        img.layout.sessions[0].disc_type,
        drivesalvage_formats::DiscType::CdRomXa
    );
    match convert(&img, &tmp.p("x.iso"), &def()) {
        Err(FormatError::NotRepresentable(m)) => assert!(m.contains("Form 2"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Nothing is left behind: no output, no temporary file.
    let left: Vec<String> = fs::read_dir(&tmp.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("x.iso"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    let form1 = raw_track(&mut rng, Mode::Mode2Form1, 0, 20);
    fs::write(tmp.p("f1.bin"), &form1).unwrap();
    fs::write(
        tmp.p("f1.cue"),
        "FILE \"f1.bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    let r = convert(&open(&tmp.p("f1.cue")).unwrap(), &tmp.p("y.iso"), &def()).unwrap();
    assert_eq!(r.damaged.count, 0);
    let y = read(&tmp.p("y.iso"));
    for (lba, s) in form1.as_chunks::<S>().0.iter().enumerate() {
        assert_eq!(&y[lba * 2048..(lba + 1) * 2048], &s[24..2072]);
    }
    // Mode 2 stored as 2336-byte bodies verifies the same way.
    let bodies: Vec<u8> = form1
        .as_chunks::<S>()
        .0
        .iter()
        .flat_map(|s| s[16..].to_vec())
        .collect();
    fs::write(tmp.p("b.bin"), &bodies).unwrap();
    fs::write(
        tmp.p("b.cue"),
        "FILE \"b.bin\" BINARY\n  TRACK 01 MODE2/2336\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    let b = open(&tmp.p("b.cue")).unwrap();
    let rep = inspect(&b, true).unwrap();
    assert_eq!(rep.verify.unwrap()[0].verified, 20);
    let r = convert(&b, &tmp.p("z.iso"), &def()).unwrap();
    assert_eq!(r.damaged.count, 0);
    assert_eq!(read(&tmp.p("z.iso")), y);
    // To raw: the sync and header are generated, the body is kept.
    let r = convert(&b, &tmp.p("r.cue"), &def()).unwrap();
    assert!(r.lossless, "cue keeps MODE2/2336: {:?}", r.losses);
    let r = convert(&b, &tmp.p("r.ccd"), &def()).unwrap();
    assert!(kinds(&r).contains(&LossKind::RawFieldsGenerated));
    assert_eq!(read(&tmp.p("r.img")), form1);
}

#[test]
fn path_refusals() {
    let tmp = Tmp::new("refuse");
    let mut rng = Rng::new(9);
    let data = raw_track(&mut rng, Mode::Mode1, 0, 10);
    fs::write(tmp.p("out.bin"), &data).unwrap();
    let cue_text = "FILE \"out.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n";
    fs::write(tmp.p("in.cue"), cue_text).unwrap();
    let img = open(&tmp.p("in.cue")).unwrap();
    let refused = |r: Result<ConvertReport, FormatError>, what: &str| match r {
        Err(FormatError::Refused(m)) => assert!(m.contains(what), "{m}"),
        other => panic!("expected refusal ({what}): {other:?}"),
    };

    // The cue sheet itself, and a BIN that would land on the input BIN.
    refused(
        convert(&img, &tmp.p("in.cue"), &def()),
        "inputs are never written",
    );
    refused(
        convert(&img, &tmp.p("out.cue"), &def()),
        "inputs are never written",
    );
    // Through `..`, a symlink and a hard link, even with --force.
    fs::create_dir(tmp.p("sub")).unwrap();
    let force = ConvertOptions {
        force: true,
        ..to(Target::Iso)
    };
    refused(
        convert(&img, &tmp.p("sub/../out.bin"), &force),
        "inputs are never written",
    );
    std::os::unix::fs::symlink(tmp.p("out.bin"), tmp.p("link.iso")).unwrap();
    refused(
        convert(&img, &tmp.p("link.iso"), &force),
        "inputs are never written",
    );
    fs::hard_link(tmp.p("out.bin"), tmp.p("hard.iso")).unwrap();
    refused(
        convert(&img, &tmp.p("hard.iso"), &force),
        "inputs are never written",
    );
    assert_eq!(read(&tmp.p("out.bin")), data);
    assert_eq!(fs::read_to_string(tmp.p("in.cue")).unwrap(), cue_text);

    // Existing outputs need --force.
    fs::write(tmp.p("exists.iso"), b"keep").unwrap();
    refused(
        convert(&img, &tmp.p("exists.iso"), &def()),
        "already exists",
    );
    assert_eq!(read(&tmp.p("exists.iso")), b"keep");
    convert(&img, &tmp.p("exists.iso"), &force).unwrap();
    assert_eq!(read(&tmp.p("exists.iso")).len(), 10 * 2048);

    // Unknown output type, wrong CloneCD name, missing directory.
    refused(convert(&img, &tmp.p("x.out"), &def()), "cannot tell");
    refused(convert(&img, &tmp.p("x.img"), &to(Target::Ccd)), ".ccd");
    assert!(convert(&img, &tmp.p("no/such/dir.iso"), &def()).is_err());

    // Device nodes and directories are not inputs.
    assert!(matches!(
        open(Path::new("/dev/null")),
        Err(FormatError::Refused(_))
    ));
    assert!(matches!(open(&tmp.0), Err(FormatError::Refused(_))));
}

fn wave(samples: &[u8]) -> Vec<u8> {
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    for x in [
        16u32.to_le_bytes().to_vec(),
        1u16.to_le_bytes().to_vec(),
        2u16.to_le_bytes().to_vec(),
    ] {
        v.extend_from_slice(&x);
    }
    v.extend_from_slice(&44_100u32.to_le_bytes());
    v.extend_from_slice(&176_400u32.to_le_bytes());
    v.extend_from_slice(&4u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"LIST");
    v.extend_from_slice(&3u32.to_le_bytes());
    v.extend_from_slice(b"abc\0"); // odd-sized chunk plus its pad byte
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    v.extend_from_slice(samples);
    v
}

#[test]
fn wave_and_motorola_files() {
    let tmp = Tmp::new("wave");
    let mut rng = Rng::new(21);
    let a = noise(&mut rng, 2 * S);
    let b = noise(&mut rng, 3 * S);
    fs::write(tmp.p("a.wav"), wave(&a)).unwrap();
    let swapped: Vec<u8> = b
        .as_chunks::<2>()
        .0
        .iter()
        .flat_map(|p| [p[1], p[0]])
        .collect();
    fs::write(tmp.p("b.raw"), swapped).unwrap();
    // Lower-case keywords and LF line ends.
    fs::write(
        tmp.p("w.cue"),
        "file \"a.wav\" wave\n track 01 audio\n index 01 00:00:00\n\
         file \"B.RAW\" motorola\n track 02 audio\n index 01 00:00:00\n",
    )
    .unwrap();
    let img = open(&tmp.p("w.cue")).unwrap();
    assert_eq!(img.layout.leadout(), 5);
    assert!(
        img.notes.iter().any(|n| n.contains("case differs")),
        "{:?}",
        img.notes
    );
    assert!(
        img.notes.iter().any(|n| n.contains("MOTOROLA")),
        "{:?}",
        img.notes
    );
    let r = convert(&img, &tmp.p("o.cue"), &def()).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    assert_eq!(read(&tmp.p("o.bin")), [&a[..], &b[..]].concat());
}

#[test]
fn cdg_tracks_keep_their_subcode() {
    let tmp = Tmp::new("cdg");
    let mut rng = Rng::new(33);
    let k = noise(&mut rng, 10 * 2448);
    fs::write(tmp.p("k.bin"), &k).unwrap();
    fs::write(
        tmp.p("k.cue"),
        "FILE \"k.bin\" BINARY\n  TRACK 01 CDG\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    let img = open(&tmp.p("k.cue")).unwrap();
    assert!(img.layout.has_subchannel());
    let r = convert(&img, &tmp.p("k2.cue"), &def()).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    assert_eq!(read(&tmp.p("k2.bin")), k);

    let r = convert(&img, &tmp.p("k.ccd"), &def()).unwrap();
    let gen = r
        .losses
        .iter()
        .find(|l| l.kind == LossKind::SubchannelGenerated)
        .unwrap();
    assert!(gen.detail.contains("CD+G"), "{}", gen.detail);
    let sub = read(&tmp.p("k.sub"));
    for (i, s) in sub.as_chunks::<96>().0.iter().enumerate() {
        let raw: [u8; 96] = k[i * 2448 + S..(i + 1) * 2448].try_into().unwrap();
        let de = subq::deinterleave(&raw);
        assert_eq!(&s[24..], &de[24..], "R-W of sector {i}");
        assert!(subq::q_crc_ok(&subq::q_of(s)));
    }
}

const MULTI_CCD: &str = "[CloneCD]\nVersion=3\n[Disc]\nTocEntries=9\nSessions=2\n\
    DataTracksScrambled=0\nCDTextLength=0\n[Session 1]\nPreGapMode=0\nPreGapSubC=0\n\
    [Session 2]\nPreGapMode=2\nPreGapSubC=0\n\
    [Entry 0]\nSession=1\nPoint=0xa0\nADR=0x01\nControl=0x00\nPMin=1\nPSec=0\nPFrame=0\n\
    [Entry 1]\nSession=1\nPoint=0xa1\nADR=0x01\nControl=0x00\nPMin=1\n\
    [Entry 2]\nSession=1\nPoint=0xa2\nADR=0x01\nControl=0x00\nPMin=0\nPSec=3\nPFrame=25\n\
    [Entry 3]\nSession=1\nPoint=0x01\nADR=0x01\nControl=0x00\nPMin=0\nPSec=2\nPFrame=0\n\
    [Entry 4]\nSession=1\nPoint=0xb0\nADR=0x05\nControl=0x00\nAMin=0\nASec=4\nAFrame=0\nPMin=79\nPSec=59\nPFrame=74\n\
    [Entry 5]\nSession=2\nPoint=0xa0\nADR=0x01\nControl=0x04\nPMin=2\nPSec=32\nPFrame=0\n\
    [Entry 6]\nSession=2\nPoint=0xa1\nADR=0x01\nControl=0x04\nPMin=2\n\
    [Entry 7]\nSession=2\nPoint=0xa2\nADR=0x01\nControl=0x04\nPMin=0\nPSec=4\nPFrame=50\n\
    [Entry 8]\nSession=2\nPoint=0x02\nADR=0x01\nControl=0x04\nPMin=0\nPSec=4\nPFrame=0\n\
    [TRACK 1]\nMODE=0\nINDEX 1=0\n[TRACK 2]\nMODE=2\nINDEX 1=150\n";

#[test]
fn multi_session_clonecd() {
    let tmp = Tmp::new("multi");
    let mut rng = Rng::new(44);
    let mut img_bytes = noise(&mut rng, 150 * S);
    img_bytes.extend(raw_track(&mut rng, Mode::Mode2Form1, 150, 50));
    fs::write(tmp.p("m.img"), &img_bytes).unwrap();
    fs::write(tmp.p("m.ccd"), MULTI_CCD).unwrap();
    let img = open(&tmp.p("m.ccd")).unwrap();
    let l = &img.layout;
    assert_eq!(l.sessions.len(), 2);
    assert_eq!(l.sessions[0].leadout, 100);
    assert_eq!(
        l.sessions[1].disc_type,
        drivesalvage_formats::DiscType::CdRomXa
    );
    assert_eq!((l.tracks[1].first, l.tracks[1].end), (150, 200));
    assert!(img.notes.iter().any(|n| n.contains("no .sub")));

    let r = convert(&img, &tmp.p("o.cue"), &def()).unwrap();
    let k = kinds(&r);
    for want in [
        LossKind::TocEntriesDropped,
        LossKind::SessionLayoutChanged,
        LossKind::OutsideTracksDropped,
    ] {
        assert!(k.contains(&want), "{want:?} missing from {:?}", r.losses);
    }
    assert_eq!(
        read(&tmp.p("o.bin")),
        [&img_bytes[..100 * S], &img_bytes[150 * S..]].concat()
    );
    let text = fs::read_to_string(tmp.p("o.cue")).unwrap();
    assert!(text.contains("REM SESSION 02"), "{text}");

    // CCD -> CCD keeps the raw TOC (B0 included); the area between the sessions
    // is not part of any track and is reported.
    let r = convert(&img, &tmp.p("o2.ccd"), &def()).unwrap();
    let k = kinds(&r);
    assert!(k.contains(&LossKind::ZeroFilled) && k.contains(&LossKind::OutsideTracksDropped));
    let a = ccd::parse(MULTI_CCD, "a").unwrap();
    let b = ccd::parse(&fs::read_to_string(tmp.p("o2.ccd")).unwrap(), "b").unwrap();
    assert_eq!(a.entries, b.entries);
    assert_eq!(a.tracks, b.tracks);
    let o2 = read(&tmp.p("o2.img"));
    assert_eq!(&o2[..100 * S], &img_bytes[..100 * S]);
    assert!(o2[100 * S..150 * S].iter().all(|&x| x == 0));
    assert_eq!(&o2[150 * S..], &img_bytes[150 * S..]);
}

#[test]
fn bare_bin_inference_and_inspect() {
    let tmp = Tmp::new("bare");
    let mut rng = Rng::new(55);
    fs::write(tmp.p("d.bin"), raw_track(&mut rng, Mode::Mode1, 0, 5)).unwrap();
    fs::write(tmp.p("a.bin"), noise(&mut rng, 4 * S)).unwrap();
    let d = open(&tmp.p("d.bin")).unwrap();
    assert_eq!(d.format, Format::Bin);
    assert_eq!(
        d.layout.tracks[0].mode,
        drivesalvage_formats::TrackMode::Mode1
    );
    let a = open(&tmp.p("a.bin")).unwrap();
    assert_eq!(
        a.layout.tracks[0].mode,
        drivesalvage_formats::TrackMode::Audio
    );
    let rep = inspect(&d, true).unwrap();
    assert_eq!(rep.tracks[0].cue_type, Some("MODE1/2352"));
    assert_eq!(rep.verify.unwrap()[0].verified, 5);
    // JSON serialises.
    let j = serde_json::to_value(inspect(&a, false).unwrap()).unwrap();
    assert_eq!(j["tracks"][0]["mode"], "audio");
}

#[test]
fn truncated_files_read_as_missing() {
    let tmp = Tmp::new("short");
    let (cue, ..) = mixed(&tmp);
    convert(&open(&cue).unwrap(), &tmp.p("a.ccd"), &def()).unwrap();
    // Cut the IMG short by 25 sectors.
    let imgb = read(&tmp.p("a.img"));
    fs::write(tmp.p("a.img"), &imgb[..800 * S]).unwrap();
    let img = open(&tmp.p("a.ccd")).unwrap();
    let rep = inspect(&img, true).unwrap();
    assert_eq!(rep.missing_sectors, 25);
    assert!(rep.has_problems());
    let r = convert(&img, &tmp.p("b.cue"), &def()).unwrap();
    assert_eq!(r.missing.count, 25);
    assert!(kinds(&r).contains(&LossKind::MissingSectors));
    assert_eq!(read(&tmp.p("b.bin")).len(), 825 * S);
}

#[test]
fn garbage_inputs_never_panic() {
    let tmp = Tmp::new("garbage");
    let (cue, ..) = mixed(&tmp);
    let base = fs::read_to_string(&cue).unwrap().into_bytes();
    let mut rng = Rng::new(77);
    for i in 0..40 {
        let len = rng.below(6000);
        let junk = noise(&mut rng, len);
        let mut mutated = base.clone();
        for _ in 0..1 + rng.below(6) {
            let at = rng.below(mutated.len());
            match rng.below(3) {
                0 => {
                    let alpha = b"0123456789:\" \nX";
                    mutated[at] = alpha[rng.below(alpha.len())];
                }
                1 => mutated.truncate(at),
                _ => {
                    let at2 = rng.below(mutated.len().max(1));
                    mutated.insert(at2.min(mutated.len()), b'\n');
                }
            }
            if mutated.is_empty() {
                break;
            }
        }
        let mut paths = Vec::new();
        for ext in ["cue", "ccd", "iso", "bin", "img"] {
            let p = tmp.p(&format!("g{i}.{ext}"));
            fs::write(&p, &junk).unwrap();
            paths.push(p);
        }
        let m = tmp.p(&format!("m{i}.cue"));
        fs::write(&m, &mutated).unwrap();
        paths.push(m);
        for (j, p) in paths.iter().enumerate() {
            if let Ok(img) = open(p) {
                // Mutated gaps can describe huge unstored areas; keep the test small.
                if img.layout.leadout() > 5000 {
                    continue;
                }
                let _ = inspect(&img, true);
                for t in [Target::Iso, Target::Cue, Target::Ccd] {
                    let out = tmp.p(&format!("o{i}-{j}.{}", t.name()));
                    let _ = convert(&img, &out, &to(t));
                }
            }
        }
    }
}
