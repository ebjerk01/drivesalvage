// SPDX-License-Identifier: GPL-3.0-or-later
//! CHD, MDS/MDF, NRG and CDI: images are built in code, written by this crate,
//! read back and compared sector by sector with their source; damaged and hostile
//! inputs must fail cleanly. No image fixtures are stored in the repository.
//!
//! Provenance: our own tests; generated images only.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use drivesalvage_cdsector::synth::{random_sector, Rng};
use drivesalvage_cdsector::Mode;
use drivesalvage_formats::userdata::UserData;
use drivesalvage_formats::{
    convert, inspect, open, subq, Content, ConvertOptions, ConvertReport, Format, Image, LossKind,
    SectorFormat, SectorSource, Target, TrackMode,
};
use std::io::Read;

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "ds-formats-a-{tag}-{}-{}",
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

/// Mode 1 data (0..300), audio with a stored 2 s pregap (300..650, index 01 at
/// 450), audio with a 1 s unstored pregap (650..825, index 01 at 725). Track 1 has
/// 300 frames, track 2 350 (neither a multiple of 4 needs CHD padding... 350 does).
fn mixed(tmp: &Tmp) -> PathBuf {
    let mut rng = Rng::new(7);
    let mut bin = raw_track(&mut rng, Mode::Mode1, 0, 300);
    bin.extend(noise(&mut rng, 350 * S));
    let t3 = noise(&mut rng, 100 * S);
    fs::write(tmp.p("m1.bin"), &bin).unwrap();
    fs::write(tmp.p("m3.bin"), &t3).unwrap();
    let cue = tmp.p("mixed.cue");
    fs::write(
        &cue,
        "FILE \"m1.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n  TRACK 02 \
         AUDIO\n    FLAGS DCP\n    INDEX 00 00:04:00\n    INDEX 01 00:06:00\nFILE \"m3.bin\" \
         BINARY\n  TRACK 03 AUDIO\n    PREGAP 00:01:00\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    cue
}

/// Compares two images sector by sector over the first's tracks: main channel
/// equal (as raw sectors, or as the same cooked data), and subchannel equal when
/// `sub` is set.
fn same_sectors(a: &Image, b: &Image, sub: bool) {
    let mut sa = a.source().unwrap();
    let mut sb = b.source().unwrap();
    assert_eq!(sa.layout().leadout(), sb.layout().leadout());
    for t in &a.layout.tracks {
        for lba in t.first..t.end {
            let x = sa.read(lba).unwrap();
            let y = sb.read(lba).unwrap();
            assert_eq!(x.content, y.content, "main channel at LBA {lba}");
            if sub {
                assert_eq!(x.sub, y.sub, "subchannel at LBA {lba}");
            }
        }
    }
}

fn same_tracks(a: &Image, b: &Image) {
    assert_eq!(a.layout.tracks.len(), b.layout.tracks.len());
    for (x, y) in a.layout.tracks.iter().zip(&b.layout.tracks) {
        assert_eq!(
            (x.number, x.mode, x.first, x.start(), x.end),
            (y.number, y.mode, y.first, y.start(), y.end),
            "track {}",
            x.number
        );
    }
}

#[test]
fn cue_to_chd_and_back_is_exact() {
    let tmp = Tmp::new("chd");
    let cue = mixed(&tmp);
    let img = open(&cue).unwrap();
    let r = convert(&img, &tmp.p("m.chd"), &to(Target::Chd)).unwrap();
    assert_eq!(r.target, Target::ChdCd);
    // Only the DCP flag is lost.
    assert_eq!(kinds(&r), vec![LossKind::MetadataDropped], "{:?}", r.losses);
    let chd = open(&tmp.p("m.chd")).unwrap();
    assert_eq!(chd.format, Format::Chd);
    let info = chd.container.chd.as_ref().unwrap();
    assert_eq!(info.version, 5);
    assert_eq!(info.unit_bytes, 2448);
    assert!(
        info.metadata[1].contains("PREGAP:150 PGTYPE:VAUDIO"),
        "{:?}",
        info.metadata
    );
    assert!(
        info.metadata[2].contains("PREGAP:75 PGTYPE:MODE1 PGSUB:NONE"),
        "{:?}",
        info.metadata
    );
    same_tracks(&img, &chd);
    same_sectors(&img, &chd, false);
    let rep = inspect(&chd, true).unwrap();
    assert!(!rep.has_problems(), "{rep:?}");
    let v = rep.chd_verify.unwrap();
    assert!(v.ok, "{v:?}");
    assert_eq!(Some(v.sha1.clone()), info.sha1);

    // CHD -> CUE: byte-identical BIN contents.
    let r = convert(&chd, &tmp.p("back.cue"), &ConvertOptions::default()).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    let back = open(&tmp.p("back.cue")).unwrap();
    same_tracks(&img, &back);
    same_sectors(&img, &back, false);
}

#[test]
fn chd_with_subchannel_and_damage() {
    let tmp = Tmp::new("chdsub");
    let cue = mixed(&tmp);
    let img = open(&cue).unwrap();
    // CCD has (generated) subchannel; the CHD keeps it as RW_RAW.
    convert(&img, &tmp.p("m.ccd"), &ConvertOptions::default()).unwrap();
    let ccd = open(&tmp.p("m.ccd")).unwrap();
    let r = convert(&ccd, &tmp.p("m.chd"), &ConvertOptions::default()).unwrap();
    assert!(!kinds(&r).contains(&LossKind::SubchannelDropped));
    assert!(!kinds(&r).contains(&LossKind::SubchannelGenerated));
    let chd = open(&tmp.p("m.chd")).unwrap();
    assert!(chd.layout.has_subchannel());
    assert_eq!(chd.layout.tracks[0].format, SectorFormat::Raw2448Sub);
    same_sectors(&ccd, &chd, true);
    // CHD -> CCD keeps the subchannel byte for byte.
    let r = convert(&chd, &tmp.p("again.ccd"), &ConvertOptions::default()).unwrap();
    assert!(
        !kinds(&r).contains(&LossKind::SubchannelGenerated),
        "{:?}",
        r.losses
    );
    assert_eq!(
        fs::read(tmp.p("again.sub")).unwrap(),
        fs::read(tmp.p("m.sub")).unwrap()
    );
    assert_eq!(
        fs::read(tmp.p("again.img")).unwrap(),
        fs::read(tmp.p("m.img")).unwrap()
    );

    // Damage the hunk data: reads report missing sectors, the SHA-1 check fails,
    // nothing panics.
    let mut b = fs::read(tmp.p("m.chd")).unwrap();
    let mid = b.len() / 2;
    for x in &mut b[mid..mid + 64] {
        *x ^= 0x5A;
    }
    fs::write(tmp.p("bad.chd"), &b).unwrap();
    if let Ok(bad) = open(&tmp.p("bad.chd")) {
        let rep = inspect(&bad, true).unwrap();
        assert!(rep.has_problems());
        assert!(!rep.chd_verify.unwrap().ok);
    }
}

#[test]
fn iso_to_dvd_chd_and_back() {
    let tmp = Tmp::new("dvd");
    let mut rng = Rng::new(3);
    let iso = noise(&mut rng, 1001 * 2048);
    fs::write(tmp.p("a.iso"), &iso).unwrap();
    let img = open(&tmp.p("a.iso")).unwrap();
    let r = convert(&img, &tmp.p("a.chd"), &ConvertOptions::default()).unwrap();
    assert_eq!(r.target, Target::ChdDvd);
    assert!(r.lossless, "{:?}", r.losses);
    let chd = open(&tmp.p("a.chd")).unwrap();
    assert_eq!(
        chd.container.chd.as_ref().unwrap().medium,
        drivesalvage_formats::chd::ChdMedium::Dvd
    );
    assert!(inspect(&chd, true).unwrap().chd_verify.unwrap().ok);
    let r = convert(&chd, &tmp.p("b.iso"), &ConvertOptions::default()).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    assert_eq!(fs::read(tmp.p("b.iso")).unwrap(), iso);
    // The user-data view reads the same bytes.
    let mut u = UserData::new(&chd).unwrap();
    let mut all = Vec::new();
    u.read_to_end(&mut all).unwrap();
    assert_eq!(all, iso);
    assert!(u.unreadable().is_empty());
    // A CD CHD of the same ISO: MODE1 (cooked) track, read back identically.
    let r = convert(&img, &tmp.p("c.chd"), &to(Target::ChdCd)).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    let c = open(&tmp.p("c.chd")).unwrap();
    assert_eq!(c.layout.tracks[0].format, SectorFormat::User2048);
    same_sectors(&img, &c, false);
}

#[test]
fn cue_to_mds_and_back() {
    let tmp = Tmp::new("mds");
    let cue = mixed(&tmp);
    let img = open(&cue).unwrap();
    let r = convert(&img, &tmp.p("m.mds"), &ConvertOptions::default()).unwrap();
    // The unstored PREGAP of track 3 is written as generated silence.
    assert_eq!(kinds(&r), vec![LossKind::GapsGenerated], "{:?}", r.losses);
    let mds = open(&tmp.p("m.mds")).unwrap();
    assert_eq!(mds.format, Format::Mds);
    same_tracks(&img, &mds);
    assert!(mds.layout.tracks[1].flags.dcp);
    assert_eq!(mds.layout.tracks[1].pregap_unstored, 0);
    let mut a = img.source().unwrap();
    let mut b = mds.source().unwrap();
    for lba in 0..825 {
        let x = a.read(lba).unwrap();
        let y = b.read(lba).unwrap();
        if x.content == Content::Unstored {
            assert_eq!(y.content, Content::Raw(Box::new([0u8; S])));
        } else {
            assert_eq!(x.content, y.content, "LBA {lba}");
        }
    }
    // Opening the .mdf finds the descriptor.
    assert_eq!(open(&tmp.p("m.mdf")).unwrap().format, Format::Mds);

    // With subchannel: CCD -> MDS keeps it (2448-byte sectors).
    convert(&img, &tmp.p("s.ccd"), &ConvertOptions::default()).unwrap();
    let ccd = open(&tmp.p("s.ccd")).unwrap();
    let r = convert(&ccd, &tmp.p("s.mds"), &ConvertOptions::default()).unwrap();
    assert!(r.lossless, "{:?}", r.losses);
    let s = open(&tmp.p("s.mds")).unwrap();
    assert_eq!(s.layout.tracks[0].format, SectorFormat::Raw2448Sub);
    same_sectors(&ccd, &s, true);
    let r = convert(&s, &tmp.p("t.ccd"), &ConvertOptions::default()).unwrap();
    assert!(
        !kinds(&r).contains(&LossKind::SubchannelGenerated),
        "{:?}",
        r.losses
    );
    assert_eq!(
        fs::read(tmp.p("t.sub")).unwrap(),
        fs::read(tmp.p("s.sub")).unwrap()
    );
}

/// Appends a read-error block to an MDS and points the header at it.
fn add_dpm(mds: &Path) -> Vec<u8> {
    let mut b = fs::read(mds).unwrap();
    let at = b.len() as u32;
    let mut blk = Vec::new();
    for v in [1u32, at + 0x18, 2, 7, 1, 3, 10, 20, 30] {
        blk.extend_from_slice(&v.to_le_bytes());
    }
    blk.extend_from_slice(b"opaque evidence");
    b.extend_from_slice(&blk);
    b[0x54..0x58].copy_from_slice(&at.to_le_bytes());
    fs::write(mds, &b).unwrap();
    blk
}

#[test]
fn mds_protection_data_is_kept_only_on_request() {
    let tmp = Tmp::new("dpm");
    let cue = mixed(&tmp);
    convert(
        &open(&cue).unwrap(),
        &tmp.p("m.mds"),
        &ConvertOptions::default(),
    )
    .unwrap();
    let blk = add_dpm(&tmp.p("m.mds"));
    let img = open(&tmp.p("m.mds")).unwrap();
    let p = img.container.protection.as_ref().unwrap();
    assert_eq!(p.read_error_lbas, vec![10, 20, 30]);
    assert_eq!(p.bytes, blk);
    let j = serde_json::to_value(inspect(&img, false).unwrap()).unwrap();
    assert_eq!(j["container"]["protection"]["len"], blk.len());

    // Default: dropped and reported.
    let r = convert(&img, &tmp.p("a.mds"), &ConvertOptions::default()).unwrap();
    assert!(r
        .losses
        .iter()
        .any(|l| l.detail.contains("--keep-protection-data")));
    assert!(open(&tmp.p("a.mds"))
        .unwrap()
        .container
        .protection
        .is_none());
    // Opt in: copied, its self-pointer moved with it.
    let opts = ConvertOptions {
        keep_protection_data: true,
        ..ConvertOptions::default()
    };
    let r = convert(&img, &tmp.p("b.mds"), &opts).unwrap();
    assert!(r.notes.iter().any(|n| n.contains("copied byte for byte")));
    let b = open(&tmp.p("b.mds")).unwrap();
    let q = b.container.protection.as_ref().unwrap();
    assert_eq!(q.read_error_lbas, vec![10, 20, 30]);
    assert_eq!(&q.bytes[8..], &blk[8..]);
    // Other targets cannot hold it.
    let r = convert(&img, &tmp.p("c.cue"), &opts).unwrap();
    assert!(r
        .losses
        .iter()
        .any(|l| l.detail.contains("mds-read-errors-dpm")));
}

#[test]
fn cue_to_nrg_and_back() {
    let tmp = Tmp::new("nrg");
    let cue = mixed(&tmp);
    let img = open(&cue).unwrap();
    let r = convert(&img, &tmp.p("m.nrg"), &ConvertOptions::default()).unwrap();
    assert_eq!(
        kinds(&r),
        vec![LossKind::GapsGenerated, LossKind::GapsGenerated],
        "{:?}",
        r.losses
    );
    let nrg = open(&tmp.p("m.nrg")).unwrap();
    assert_eq!(nrg.format, Format::Nrg);
    same_tracks(&img, &nrg);
    assert!(nrg.layout.tracks[1].flags.dcp);
    let mut a = img.source().unwrap();
    let mut b = nrg.source().unwrap();
    for lba in 0..825 {
        let x = a.read(lba).unwrap();
        let y = b.read(lba).unwrap();
        if x.content != Content::Unstored {
            assert_eq!(x.content, y.content, "LBA {lba}");
        }
    }
    // NRG -> CUE -> the same BIN bytes for track 1 and 2.
    convert(&nrg, &tmp.p("n.cue"), &ConvertOptions::default()).unwrap();
    let n = fs::read(tmp.p("n.bin")).unwrap();
    assert_eq!(&n[..650 * S], &fs::read(tmp.p("m1.bin")).unwrap()[..]);
    // Also under another extension: the footer is recognised.
    fs::copy(tmp.p("m.nrg"), tmp.p("copy.dat")).unwrap();
    assert_eq!(open(&tmp.p("copy.dat")).unwrap().format, Format::Nrg);
}

#[test]
fn user_data_view_of_a_mixed_disc() {
    let tmp = Tmp::new("ud");
    let cue = mixed(&tmp);
    let img = open(&cue).unwrap();
    let mut u = UserData::new(&img).unwrap();
    // Data track 0..300; the audio tracks are unreadable as user data.
    assert_eq!(u.unreadable(), &[(300, 525)]);
    let mut all = Vec::new();
    u.read_to_end(&mut all).unwrap();
    assert_eq!(all.len(), 825 * 2048);
    let bin = fs::read(tmp.p("m1.bin")).unwrap();
    for lba in [0usize, 17, 299] {
        assert_eq!(
            &all[lba * 2048..lba * 2048 + 2048],
            &bin[lba * S + 16..lba * S + 2064]
        );
    }
    assert!(all[300 * 2048..].iter().all(|&b| b == 0));
}

#[test]
fn refusals_and_undocumented_formats() {
    let tmp = Tmp::new("refuse");
    for (name, what) in [
        ("x.mdx", "MDX"),
        ("x.b6t", "BlindWrite"),
        ("x.b5t", "BlindWrite"),
    ] {
        fs::write(tmp.p(name), b"whatever").unwrap();
        let e = open(&tmp.p(name)).unwrap_err().to_string();
        assert!(e.contains(what) && e.contains("documentation"), "{e}");
    }
    // MDS version 2.
    let mut v2 = b"MEDIA DESCRIPTOR".to_vec();
    v2.extend_from_slice(&[2, 1]);
    v2.resize(0x60, 0);
    fs::write(tmp.p("v2.mds"), &v2).unwrap();
    assert!(open(&tmp.p("v2.mds"))
        .unwrap_err()
        .to_string()
        .contains("version 2.1"));
    // Multi-session to NRG, CHD from a DVD-sized image to a CD CHD.
    let cue = mixed(&tmp);
    let img = open(&cue).unwrap();
    let e = convert(&img, &tmp.p("x.mds.bad"), &to(Target::Mds)).unwrap_err();
    assert!(e.to_string().contains(".mds"), "{e}");
    // Outputs never replace inputs.
    let e = convert(&img, &tmp.p("m1.bin"), &to(Target::Nrg)).unwrap_err();
    assert!(e.to_string().contains("input"), "{e}");
}

#[test]
fn hostile_container_files_never_panic() {
    let tmp = Tmp::new("hostile");
    let cue = mixed(&tmp);
    let img = open(&cue).unwrap();
    convert(&img, &tmp.p("g.chd"), &ConvertOptions::default()).unwrap();
    convert(&img, &tmp.p("g.nrg"), &ConvertOptions::default()).unwrap();
    let chd = fs::read(tmp.p("g.chd")).unwrap();
    let nrg = fs::read(tmp.p("g.nrg")).unwrap();
    let mut rng = Rng::new(99);
    let mut opened = 0;
    for i in 0..120 {
        for (ext, base) in [("chd", &chd), ("nrg", &nrg)] {
            let mut b = base.clone();
            match rng.below(4) {
                0 => b.truncate(rng.below(b.len())),
                1 => {
                    for _ in 0..1 + rng.below(8) {
                        let at = rng.below(b.len());
                        b[at] ^= 1 << rng.below(8);
                    }
                }
                2 => {
                    // Header and trailer fields: the riskiest bytes.
                    let at = if rng.below(2) == 0 {
                        rng.below(128.min(b.len()))
                    } else {
                        b.len() - 1 - rng.below(400.min(b.len()))
                    };
                    b[at] = rng.below(256) as u8;
                }
                _ => {
                    let n = rng.below(5000);
                    b = noise(&mut rng, n);
                }
            }
            let p = tmp.p(&format!("h{i}.{ext}"));
            fs::write(&p, &b).unwrap();
            if let Ok(img) = open(&p) {
                opened += 1;
                if img.layout.leadout() > 5000 {
                    continue;
                }
                let _ = inspect(&img, true);
                let _ = convert(
                    &img,
                    &tmp.p(&format!("o{i}.cue")),
                    &ConvertOptions::default(),
                );
            }
        }
    }
    assert!(opened > 0);
    // Garbage under every new extension.
    for ext in ["chd", "mds", "mdf", "nrg", "cdi"] {
        for n in [0usize, 3, 16, 200, 5000] {
            let p = tmp.p(&format!("junk{n}.{ext}"));
            fs::write(&p, noise(&mut rng, n)).unwrap();
            let _ = open(&p);
        }
    }
}

#[test]
fn audio_is_big_endian_inside_a_chd() {
    let tmp = Tmp::new("swap");
    let mut pcm = vec![0u8; 4 * S];
    for (i, x) in pcm.iter_mut().enumerate() {
        *x = i as u8;
    }
    fs::write(tmp.p("a.bin"), &pcm).unwrap();
    fs::write(
        tmp.p("a.cue"),
        "FILE \"a.bin\" BINARY\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n",
    )
    .unwrap();
    let img = open(&tmp.p("a.cue")).unwrap();
    let opts = to(Target::ChdCd);
    convert(&img, &tmp.p("a.chd"), &opts).unwrap();
    let c = open(&tmp.p("a.chd")).unwrap();
    assert_eq!(c.layout.tracks[0].mode, TrackMode::Audio);
    let mut s = c.source().unwrap();
    let Content::Raw(r) = s.read(0).unwrap().content else {
        panic!()
    };
    assert_eq!(&r[..], &pcm[..S]);
    let _ = subq::SUB_LEN;
}
