// SPDX-License-Identifier: GPL-3.0-or-later
//! decode(encode(x)) == x for every format, plus damage, voting, drift and
//! hostile inputs.

use std::path::PathBuf;

use crate::disk::{self, DecodeOptions, Decoded, Geometry, MapStatus};
use crate::secimg::{SecRecord, SecTrack};
use crate::synth::{self, CellTrack, Noise, Rng, SynthSector};
use crate::track::{Encoding, FluxTrack, RawTrack};
use crate::vote::SectorStatus;
use crate::{hfe, imd, kryoflux, scp, td0, Input, InputKind};

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-flux-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn never() -> bool {
    false
}

fn decode_input(input: &Input, opts: &DecodeOptions) -> Decoded {
    crate::decode(input, opts, &never, &mut |_, _| {}).unwrap()
}

/// IBM tracks for a geometry; `edit` may damage sectors.
fn ibm_cells(
    geo: Geometry,
    enc: Encoding,
    data: &[u8],
    gap3: usize,
    total: usize,
    edit: &dyn Fn(&mut SynthSector),
) -> Vec<(u8, u8, CellTrack)> {
    let size = geo.size as usize;
    let code = (geo.size / 128).trailing_zeros() as u8;
    let mut out = Vec::new();
    for c in 0..geo.cyls as u8 {
        for h in 0..geo.heads {
            let base = ((usize::from(c) * usize::from(geo.heads) + usize::from(h))
                * usize::from(geo.sectors))
                * size;
            let secs: Vec<SynthSector> = (0..geo.sectors)
                .map(|s| {
                    let off = base + usize::from(s) * size;
                    let mut x = SynthSector {
                        cyl: c,
                        head: h,
                        sector: geo.first_sector + s,
                        size_code: code,
                        data: data[off..off + size].to_vec(),
                        ..Default::default()
                    };
                    edit(&mut x);
                    x
                })
                .collect();
            out.push((c, h, synth::ibm_track(enc, &secs, gap3, total)));
        }
    }
    out
}

fn noisy() -> Noise {
    Noise {
        jitter: 0.08,
        drift: 0.02,
        speed: 1.015,
        seed: 7,
    }
}

fn to_flux(
    cells: &[(u8, u8, CellTrack)],
    cell_ns: f64,
    revs: usize,
    noise: &Noise,
) -> Vec<FluxTrack> {
    cells
        .iter()
        .map(|(c, h, t)| synth::cells_to_flux(t, cell_ns, revs, noise, *c, *h))
        .collect()
}

fn map_status_at(img: &disk::Image, pos: u64) -> MapStatus {
    img.map
        .iter()
        .find(|m| m.pos <= pos && pos < m.pos + m.size)
        .unwrap()
        .status
}

#[test]
fn pc_1440_scp_with_noise() {
    let geo = disk::known("pc-1440").unwrap().geometry;
    let data = Rng(1).bytes(geo.bytes() as usize);
    let cells = ibm_cells(
        geo,
        Encoding::IbmMfm,
        &data,
        84,
        synth::cells_per_rev(500.0, 300.0),
        &|_| {},
    );
    let scp = synth::write_scp(&to_flux(&cells, 1000.0, 2, &noisy()));
    let dir = scratch("pc1440");
    let p = dir.join("disk.scp");
    std::fs::write(&p, &scp).unwrap();
    let input = crate::open(&p).unwrap();
    assert_eq!(input.kind(), InputKind::Scp);
    let d = decode_input(&input, &DecodeOptions::default());
    let l = d.layout.as_ref().unwrap();
    assert_eq!(l.name, "PC 1.44M (3.5\" HD)");
    let img = d.image.as_ref().unwrap();
    assert_eq!(img.data, data);
    let r = d.report();
    let t = r.totals.unwrap();
    assert_eq!(t.good, 2880);
    assert_eq!(t.bytes_good, geo.bytes());
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    let t0 = &r.tracks[0];
    assert_eq!(t0.encoding, Some(Encoding::IbmMfm));
    assert!(
        (t0.data_rate_kbps.unwrap() - 500.0 / 1.015).abs() < 15.0,
        "{:?}",
        t0.data_rate_kbps
    );
    assert!(
        (t0.rpm.unwrap() - 300.0 / 1.015).abs() < 3.0,
        "{:?}",
        t0.rpm
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn damage_vote_and_map() {
    // 720K, 3 revolutions. Track 0.0 sector 3: bad CRC on every read;
    // sector 4: weak bytes; sector 5: no data field; sector 6: ID CRC bad.
    // Track 1.0 sector 2: a different single-bit error in each revolution
    // (votes to the right data). Track 2.1 sector 9: bad in revolution 0
    // only.
    let geo = disk::known("pc-720").unwrap().geometry;
    let data = Rng(2).bytes(geo.bytes() as usize);
    let total = synth::cells_per_rev(250.0, 300.0);
    let damage = |s: &mut SynthSector| match (s.cyl, s.head, s.sector) {
        (0, 0, 3) => s.bad_crc = true,
        (0, 0, 4) => s.weak = Some(100..140),
        (0, 0, 5) => s.no_data = true,
        (0, 0, 6) => s.bad_id = true,
        _ => {}
    };
    let base = ibm_cells(geo, Encoding::IbmMfm, &data, 84, total, &damage);
    let mut fl = to_flux(&base, 2000.0, 3, &noisy());
    // Replace the revolutions of two tracks with per-revolution variants.
    let per_rev = |rev: usize, s: &mut SynthSector| {
        damage(s);
        if (s.cyl, s.head, s.sector) == (1, 0, 2) {
            s.crc_of = Some(s.data.clone());
            s.data[rev * 100] ^= 1 << rev;
        }
        if (s.cyl, s.head, s.sector) == (2, 1, 9) && rev == 0 {
            s.bad_crc = true;
        }
    };
    for (c, h) in [(1u8, 0u8), (2, 1)] {
        let mut ft = FluxTrack {
            cyl: c,
            head: h,
            ..Default::default()
        };
        for rev in 0..3 {
            let cells = ibm_cells(geo, Encoding::IbmMfm, &data, 84, total, &|s| {
                per_rev(rev, s)
            });
            let ct = &cells
                .iter()
                .find(|(cc, hh, _)| (*cc, *hh) == (c, h))
                .unwrap()
                .2;
            let one = synth::cells_to_flux(ct, 2000.0, 1, &noisy(), c, h);
            ft.index.push(ft.flux_ns.len());
            ft.flux_ns.extend_from_slice(&one.flux_ns);
            ft.rev_ns.extend_from_slice(&one.rev_ns);
        }
        let k = fl.iter().position(|t| (t.cyl, t.head) == (c, h)).unwrap();
        fl[k] = ft;
    }
    // Leave out cylinder 79 head 1: untried.
    fl.retain(|t| (t.cyl, t.head) != (79, 1));
    let scp_img = scp::Scp::parse(synth::write_scp(&fl)).unwrap();
    let input = Input::Flux(InputKind::Scp, Box::new(scp_img));
    let d = decode_input(&input, &DecodeOptions::default());
    let img = d.image.as_ref().unwrap();
    assert_eq!(d.layout.as_ref().unwrap().geometry, geo);
    let slot = |c: usize, h: usize, s: usize| (c * 2 + h) * 9 + (s - 1);
    assert_eq!(img.slots[slot(0, 0, 3)], SectorStatus::Bad);
    assert_eq!(img.slots[slot(0, 0, 4)], SectorStatus::Weak);
    assert_eq!(img.slots[slot(0, 0, 5)], SectorStatus::NoData);
    assert_eq!(img.slots[slot(0, 0, 6)], SectorStatus::Missing);
    assert_eq!(img.slots[slot(1, 0, 2)], SectorStatus::Voted);
    assert_eq!(img.slots[slot(2, 1, 9)], SectorStatus::Good);
    assert_eq!(img.slots[slot(79, 1, 1)], SectorStatus::Untried);
    let s29 = d
        .disk
        .sectors
        .iter()
        .find(|s| (s.cyl, s.head, s.sector) == (2, 1, 9))
        .unwrap();
    assert_eq!(s29.rev, Some(1));
    let off = |c: usize, h: usize, s: usize| slot(c, h, s) * 512;
    for (c, h, s) in [(1, 0, 2), (2, 1, 9), (0, 0, 1), (40, 1, 9)] {
        assert_eq!(
            img.data[off(c, h, s)..off(c, h, s) + 512],
            data[off(c, h, s)..off(c, h, s) + 512]
        );
        assert_eq!(map_status_at(img, off(c, h, s) as u64), MapStatus::Good);
    }
    // The bad sector's best data is still written (one bit flipped? no: the
    // CRC is wrong, the data right).
    assert_eq!(
        img.data[off(0, 0, 3)..off(0, 0, 3) + 512],
        data[off(0, 0, 3)..off(0, 0, 3) + 512]
    );
    for (c, h, s) in [(0, 0, 3), (0, 0, 4), (0, 0, 5), (0, 0, 6)] {
        assert_eq!(map_status_at(img, off(c, h, s) as u64), MapStatus::Bad);
    }
    assert_eq!(map_status_at(img, off(79, 1, 1) as u64), MapStatus::Untried);
    let r = d.report();
    let t = r.totals.unwrap();
    assert_eq!(
        (t.bad, t.weak, t.no_data, t.missing, t.voted, t.untried),
        (1, 1, 1, 1, 1, 9)
    );
    let t00 = r.tracks.iter().find(|t| (t.cyl, t.head) == (0, 0)).unwrap();
    assert_eq!(
        (t00.good, t00.bad, t00.weak, t00.no_data, t00.missing),
        (5, 1, 1, 1, 1)
    );
}

#[test]
fn amiga_kryoflux_folder() {
    let geo = disk::known("amiga-dd").unwrap().geometry;
    let data = Rng(3).bytes(geo.bytes() as usize);
    let dir = scratch("amiga");
    let total = synth::cells_per_rev(250.0, 300.0);
    let mut rng = Rng(9);
    for c in 0..80u8 {
        for h in 0..2u8 {
            let t = usize::from(c) * 2 + usize::from(h);
            let bad: &[u8] = if t == 5 { &[3] } else { &[] };
            let mut ct = synth::amiga_track(
                c,
                h,
                &data[t * 11 * 512..(t + 1) * 11 * 512],
                bad,
                &[],
                total,
            );
            // Amiga tracks are not index aligned: rotate.
            let n = ct.cells.len();
            ct.cells.rotate_left((rng.next_u64() as usize) % n);
            let f = synth::cells_to_flux(&ct, 2000.0, 2, &noisy(), c, h);
            std::fs::write(
                dir.join(format!("track{c:02}.{h}.raw")),
                synth::write_kryoflux(&f),
            )
            .unwrap();
        }
    }
    let input = crate::open(&dir.join("track00.0.raw")).unwrap();
    assert_eq!(input.kind(), InputKind::KryoFlux);
    let d = decode_input(&input, &DecodeOptions::default());
    let l = d.layout.as_ref().unwrap();
    assert_eq!(l.name, "Amiga DD 880K");
    let img = d.image.as_ref().unwrap();
    let t = d.report().totals.unwrap();
    assert_eq!((t.good, t.bad), (1759, 1));
    let bad_off = (5 * 11 + 3) * 512;
    assert_eq!(img.data[..bad_off], data[..bad_off]);
    assert_eq!(img.data[bad_off + 512..], data[bad_off + 512..]);
    assert_eq!(img.slots[5 * 11 + 3], SectorStatus::Bad);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn fm_8inch_hfe() {
    let geo = disk::known("ibm-3740").unwrap().geometry;
    let data = Rng(4).bytes(geo.bytes() as usize);
    let cells = ibm_cells(
        geo,
        Encoding::IbmFm,
        &data,
        27,
        synth::cells_per_rev(250.0, 360.0),
        &|_| {},
    );
    let tracks: Vec<Vec<Vec<u8>>> = cells
        .iter()
        .map(|(_, _, t)| vec![t.cells.clone()])
        .collect();
    let h = hfe::Hfe::parse(synth::write_hfe(&tracks, 250, 360, 2)).unwrap();
    let d = decode_input(
        &Input::Flux(InputKind::Hfe, Box::new(h)),
        &DecodeOptions::default(),
    );
    assert_eq!(
        d.layout.as_ref().unwrap().name,
        "IBM 3740 8\" single density"
    );
    assert_eq!(d.image.as_ref().unwrap().data, data);
    let r = d.report();
    assert_eq!(r.tracks[0].encoding, Some(Encoding::IbmFm));
    assert_eq!(r.tracks[0].rpm, Some(360.0));
}

#[test]
fn hfe_wraps_sector_across_index_and_amstrad_ids() {
    // Amstrad CPC data format (IDs C1-C9, 40 tracks, one side), with the
    // track rotated so a sector straddles the end of the HFE revolution.
    let geo = disk::known("amstrad-data").unwrap().geometry;
    let data = Rng(5).bytes(geo.bytes() as usize);
    let cells = ibm_cells(
        geo,
        Encoding::IbmMfm,
        &data,
        82,
        synth::cells_per_rev(250.0, 300.0),
        &|_| {},
    );
    let tracks: Vec<Vec<Vec<u8>>> = cells
        .iter()
        .map(|(_, _, t)| {
            let mut c = t.cells.clone();
            c.rotate_left(40_000);
            vec![c]
        })
        .collect();
    let h = hfe::Hfe::parse(synth::write_hfe(&tracks, 250, 300, 0)).unwrap();
    let d = decode_input(
        &Input::Flux(InputKind::Hfe, Box::new(h)),
        &DecodeOptions::default(),
    );
    assert_eq!(d.layout.as_ref().unwrap().name, "Amstrad CPC data format");
    assert_eq!(d.image.as_ref().unwrap().data, data);
}

#[test]
fn forty_tracks_in_eighty_track_drive_and_slow_drive() {
    // A 360K disk read in an 80-track drive at 360 rpm: physical cylinder
    // 2k holds cylinder k, odd cylinders are blank; flux is 20 % faster.
    let geo = disk::known("pc-360").unwrap().geometry;
    let data = Rng(6).bytes(geo.bytes() as usize);
    let cells = ibm_cells(
        geo,
        Encoding::IbmMfm,
        &data,
        80,
        synth::cells_per_rev(250.0, 300.0),
        &|_| {},
    );
    let fast = Noise {
        speed: 300.0 / 360.0,
        ..noisy()
    };
    let mut fl = Vec::new();
    for (c, h, t) in &cells {
        let mut f = synth::cells_to_flux(t, 2000.0, 2, &fast, *c, *h);
        f.cyl = c * 2;
        fl.push(f);
        let blank = CellTrack {
            cells: vec![0; 1000],
            weak: std::iter::once(0..1000).collect(),
        };
        fl.push(synth::cells_to_flux(
            &blank,
            2000.0,
            2,
            &fast,
            c * 2 + 1,
            *h,
        ));
    }
    let s = scp::Scp::parse(synth::write_scp(&fl)).unwrap();
    let d = decode_input(
        &Input::Flux(InputKind::Scp, Box::new(s)),
        &DecodeOptions::default(),
    );
    assert_eq!(d.layout.as_ref().unwrap().name, "PC 360K (5.25\" DD)");
    assert_eq!(d.image.as_ref().unwrap().data, data);
    let r = d.report();
    assert_eq!(r.totals.unwrap().good, 720);
    let t1 = r.tracks.iter().find(|t| (t.cyl, t.head) == (1, 0)).unwrap();
    assert_eq!(t1.encoding, None);
    assert!(
        (r.tracks[0].rpm.unwrap() - 360.0).abs() < 4.0,
        "{:?}",
        r.tracks[0].rpm
    );
}

fn sector_tracks(geo: Geometry, enc: Encoding, rate: f64, data: &[u8]) -> Vec<SecTrack> {
    let size = geo.size as usize;
    let mut v = Vec::new();
    for c in 0..geo.cyls as u8 {
        for h in 0..geo.heads {
            let base = ((usize::from(c) * usize::from(geo.heads) + usize::from(h))
                * usize::from(geo.sectors))
                * size;
            // Interleaved sector order, as many tools record it.
            let n = geo.sectors;
            let order: Vec<u8> = (0..n)
                .map(|i| if n % 2 == 1 { (i * 2) % n } else { i })
                .collect();
            v.push(SecTrack {
                cyl: c,
                head: h,
                encoding: enc,
                rate_kbps: Some(rate),
                sectors: order
                    .iter()
                    .map(|&s| SecRecord {
                        cyl: c,
                        head: h,
                        sector: geo.first_sector + s,
                        size_code: (geo.size / 128).trailing_zeros() as u8,
                        status: SectorStatus::Good,
                        deleted: false,
                        data: data[base + usize::from(s) * size..base + usize::from(s + 1) * size]
                            .to_vec(),
                    })
                    .collect(),
            });
        }
    }
    v
}

fn sector_fixture() -> (Geometry, Vec<u8>, Vec<SecTrack>) {
    let geo = disk::known("pc-360").unwrap().geometry;
    let mut data = Rng(8).bytes(geo.bytes() as usize);
    // Some fill sectors (compressible) and a two-byte pattern.
    data[..512].fill(0xE5);
    for (i, b) in data[512 * 5..512 * 6].iter_mut().enumerate() {
        *b = if i % 2 == 0 { 0xDE } else { 0xAD };
    }
    let mut tracks = sector_tracks(geo, Encoding::IbmMfm, 250.0, &data);
    tracks[3].sectors[2].status = SectorStatus::Bad;
    tracks[4].sectors[0].status = SectorStatus::NoData;
    tracks[4].sectors[0].data.clear();
    tracks[6].sectors[1].deleted = true;
    (geo, data, tracks)
}

fn check_sector_fixture(d: &Decoded, data: &[u8], tracks: &[SecTrack]) {
    let img = d.image.as_ref().unwrap();
    assert_eq!(d.layout.as_ref().unwrap().name, "PC 360K (5.25\" DD)");
    let bad = |t: usize, k: usize| {
        let s = &tracks[t].sectors[k];
        ((usize::from(s.cyl) * 2 + usize::from(s.head)) * 9 + usize::from(s.sector - 1)) * 512
    };
    let (b1, b2) = (bad(3, 2), bad(4, 0));
    assert_eq!(map_status_at(img, b1 as u64), MapStatus::Bad);
    assert_eq!(map_status_at(img, b2 as u64), MapStatus::Bad);
    let mut want = data.to_vec();
    want[b2..b2 + 512].fill(0);
    assert_eq!(img.data, want);
    let t = d.report().totals.unwrap();
    assert_eq!((t.good, t.bad, t.no_data), (718, 1, 1));
}

#[test]
fn imd_round_trip() {
    let (_, data, tracks) = sector_fixture();
    let f = synth::write_imd(&tracks, "test disk\r\n");
    let img = imd::parse(&f).unwrap();
    assert!(img
        .details
        .iter()
        .any(|(k, v)| k == "comment" && v == "test disk"));
    let d = decode_input(
        &Input::Sectors(InputKind::Imd, img),
        &DecodeOptions::default(),
    );
    check_sector_fixture(&d, &data, &tracks);
}

#[test]
fn td0_round_trip_plain_and_advanced() {
    let (_, data, tracks) = sector_fixture();
    for advanced in [false, true] {
        let f = synth::write_td0(&tracks, advanced, Some("made by\nthe tests"));
        assert!(td0::sniff(&f));
        let img = td0::parse(&f).unwrap();
        assert!(img.warnings.is_empty(), "{:?}", img.warnings);
        let d = decode_input(
            &Input::Sectors(InputKind::Td0, img),
            &DecodeOptions::default(),
        );
        check_sector_fixture(&d, &data, &tracks);
    }
}

#[test]
fn forced_geometry_and_encoding() {
    let (_, data, tracks) = sector_fixture();
    let img = imd::parse(&synth::write_imd(&tracks, "")).unwrap();
    let opts = DecodeOptions {
        geometry: Some(Geometry::parse("42/2/9/512").unwrap()),
        ..Default::default()
    };
    let d = decode_input(&Input::Sectors(InputKind::Imd, img), &opts);
    let im = d.image.as_ref().unwrap();
    assert_eq!(im.data.len(), 42 * 2 * 9 * 512);
    assert_eq!(im.data[..512], [0xE5; 512]);
    assert_eq!(im.data[512 * 9..512 * 18], data[512 * 9..512 * 18]);
    let t = d.report().totals.unwrap();
    // Cylinders 40 and 41 were not in the image: untried.
    assert_eq!(t.untried, 36);
    assert!(Geometry::parse("0/2/9/512").is_none());
    assert!(Geometry::parse("80/3/9/512").is_none());
    assert!(Geometry::parse("80/2/9/500").is_none());
    assert_eq!(Geometry::parse("80x2x11x512x0").unwrap().first_sector, 0);
}

/// Truncations and bit flips of every format: errors are fine, panics and
/// runaway allocations are not.
#[test]
fn hostile_inputs() {
    let geo = Geometry::parse("2/2/9/512").unwrap();
    let data = Rng(10).bytes(geo.bytes() as usize);
    let cells = ibm_cells(
        geo,
        Encoding::IbmMfm,
        &data,
        84,
        synth::cells_per_rev(250.0, 300.0),
        &|_| {},
    );
    let fl = to_flux(&cells, 2000.0, 1, &noisy());
    let tracks: Vec<Vec<Vec<u8>>> = cells
        .chunks(2)
        .map(|p| p.iter().map(|(_, _, t)| t.cells.clone()).collect())
        .collect();
    let st = sector_tracks(geo, Encoding::IbmMfm, 250.0, &data);
    let samples: Vec<(&str, Vec<u8>)> = vec![
        ("scp", synth::write_scp(&fl)),
        ("kf", synth::write_kryoflux(&fl[0])),
        ("hfe", synth::write_hfe(&tracks, 250, 300, 0)),
        ("imd", synth::write_imd(&st, "x")),
        ("td0", synth::write_td0(&st, false, Some("c"))),
        ("td0a", synth::write_td0(&st, true, None)),
    ];
    let mut rng = Rng(11);
    let opts = DecodeOptions {
        max_revs: Some(1),
        ..Default::default()
    };
    let run = |kind: &str, d: Vec<u8>| {
        let input = match kind {
            "scp" => scp::Scp::parse(d)
                .ok()
                .map(|s| Input::Flux(InputKind::Scp, Box::new(s))),
            "hfe" => hfe::Hfe::parse(d)
                .ok()
                .map(|s| Input::Flux(InputKind::Hfe, Box::new(s))),
            "kf" => {
                if let Ok((t, _)) = kryoflux::parse_stream(&d, 0, 0) {
                    let _ = disk::decode_track(&RawTrack::Flux(t), &DecodeOptions::default());
                }
                None
            }
            "imd" => imd::parse(&d)
                .ok()
                .map(|s| Input::Sectors(InputKind::Imd, s)),
            _ => td0::parse(&d)
                .ok()
                .map(|s| Input::Sectors(InputKind::Td0, s)),
        };
        if let Some(i) = input {
            if let Input::Flux(_, src) = &i {
                // Decoding every track of a fuzzed file is slow in debug
                // builds: read every track, decode the first.
                for (c, h) in src.tracks() {
                    let _ = src.read_track(c, h);
                }
                if let Some(&(c, h)) = src.tracks().first() {
                    if let Ok(t) = src.read_track(c, h) {
                        let _ = disk::decode_track(&t, &opts);
                    }
                }
            } else {
                let _ = crate::decode(&i, &opts, &never, &mut |_, _| {});
            }
        }
    };
    for (kind, d) in &samples {
        for k in 0..24 {
            let cut = (d.len() * k / 24).max(1);
            run(kind, d[..cut].to_vec());
        }
        for _ in 0..24 {
            let mut x = d.clone();
            for _ in 0..8 {
                let i = (rng.next_u64() as usize) % x.len().min(4096);
                x[i] ^= 1 << (rng.next_u64() % 8);
            }
            run(kind, x);
        }
        for _ in 0..4 {
            let mut x = d.clone();
            let i = (rng.next_u64() as usize) % x.len();
            x[i] ^= 0xFF;
            run(kind, x);
        }
    }
    // Pure junk with valid signatures.
    for sig in [&b"SCP"[..], b"HXCPICFE", b"HXCHFEV3", b"IMD ", b"td", b"TD"] {
        for n in [0usize, 7, 100, 3000] {
            let mut x = sig.to_vec();
            x.extend(Rng(n as u64).bytes(n));
            let kind = match sig {
                b"SCP" => "scp",
                b"IMD " => "imd",
                b"td" | b"TD" => "td0",
                _ => "hfe",
            };
            run(kind, x);
        }
    }
}

#[test]
fn apple2_dos_and_prodos_order() {
    use crate::apple2::{DOS_ORDER, PRODOS_ORDER};
    let geo = disk::known("apple2-dos").unwrap().geometry;
    let data = Rng(12).bytes(geo.bytes() as usize);
    let mut fl = Vec::new();
    for t in 0..35u8 {
        let base = usize::from(t) * 16 * 256;
        let phys: Vec<Vec<u8>> = (0..16)
            .map(|p| {
                let l = usize::from(DOS_ORDER[p]);
                data[base + l * 256..base + (l + 1) * 256].to_vec()
            })
            .collect();
        let bad: &[u8] = if t == 17 { &[5] } else { &[] };
        let ct = synth::apple2_track(t, &phys, 254, bad, 50_000);
        fl.push(synth::cells_to_flux(&ct, 4000.0, 2, &noisy(), t, 0));
    }
    let s = scp::Scp::parse(synth::write_scp(&fl)).unwrap();
    let input = Input::Flux(InputKind::Scp, Box::new(s));
    let d = decode_input(&input, &DecodeOptions::default());
    assert_eq!(
        d.layout.as_ref().unwrap().name,
        "Apple II DOS 3.3 140K (.do/.dsk)"
    );
    let img = d.image.as_ref().unwrap();
    let bad = (17 * 16 + usize::from(DOS_ORDER[5])) * 256;
    assert_eq!(img.data[..bad], data[..bad]);
    assert_eq!(img.data[bad + 256..], data[bad + 256..]);
    assert_eq!(img.slots[bad / 256], SectorStatus::Bad);
    let r = d.report();
    assert!(
        (r.tracks[0].data_rate_kbps.unwrap() - 250.0 / 1.015).abs() < 8.0,
        "{:?}",
        r.tracks[0].data_rate_kbps
    );
    // The same disk in ProDOS order.
    let opts = DecodeOptions {
        order: Some(disk::SectorOrder::ProDos),
        ..Default::default()
    };
    let d = decode_input(&input, &opts);
    assert_eq!(
        d.layout.as_ref().unwrap().name,
        "Apple II ProDOS 140K (.po)"
    );
    let img = d.image.as_ref().unwrap();
    for p in 0..16usize {
        let (dl, pl) = (usize::from(DOS_ORDER[p]), usize::from(PRODOS_ORDER[p]));
        assert_eq!(
            img.data[pl * 256..(pl + 1) * 256],
            data[dl * 256..(dl + 1) * 256]
        );
    }
}
