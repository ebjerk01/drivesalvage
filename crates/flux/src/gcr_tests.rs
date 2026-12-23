// SPDX-License-Identifier: GPL-3.0-or-later
//! GCR formats: decode(encode(x)) == x for Commodore 1541, Macintosh
//! 400K/800K and Apple II DOS 3.2, plus damage, voting, speed zones,
//! containers and hostile input.

use crate::container::{self, Container, ErrorInfo};
use crate::disk::{self, DecodeOptions, Decoded, Geometry, MapStatus};
use crate::synth::{self, CellTrack, Noise, Rng, SynthSector};
use crate::track::{BitTrack, Encoding, FluxTrack};
use crate::vote::SectorStatus;
use crate::{c64, dos32, g64, hfe, mac, scp, Input, InputKind};

fn never() -> bool {
    false
}

fn decode_input(input: &Input, opts: &DecodeOptions) -> Decoded {
    crate::decode(input, opts, &never, &mut |_, _| {}).unwrap()
}

fn noisy(seed: u64) -> Noise {
    Noise {
        jitter: 0.08,
        drift: 0.02,
        speed: 1.015,
        seed,
    }
}

fn scp_input(fl: &[FluxTrack]) -> Input {
    let s = scp::Scp::parse(synth::write_scp(fl)).unwrap();
    Input::Flux(InputKind::Scp, Box::new(s))
}

/// Several revolutions, each from its own cell track.
fn revs_to_flux(revs: &[CellTrack], cell_ns: f64, cyl: u8, head: u8, seed: u64) -> FluxTrack {
    let mut ft = FluxTrack {
        cyl,
        head,
        ..Default::default()
    };
    for (k, ct) in revs.iter().enumerate() {
        let one = synth::cells_to_flux(ct, cell_ns, 1, &noisy(seed + k as u64), cyl, head);
        ft.index.push(ft.flux_ns.len());
        ft.flux_ns.extend_from_slice(&one.flux_ns);
        ft.rev_ns.extend_from_slice(&one.rev_ns);
    }
    ft
}

fn slot_of(geo: &Geometry, cyl: u16, head: u8, sector: u8) -> usize {
    geo.track_base(cyl, head) + usize::from(sector)
}

/// The sectors of one C64 track from the image data.
fn c64_sectors(
    geo: &Geometry,
    data: &[u8],
    track: u8,
    edit: &dyn Fn(&mut SynthSector),
) -> Vec<SynthSector> {
    let cyl = u16::from(track - 1);
    (0..geo.sectors_on(cyl))
        .map(|s| {
            let off = slot_of(geo, cyl, 0, s) * 256;
            let mut x = SynthSector {
                cyl: track - 1,
                head: 0,
                sector: s,
                size_code: 1,
                data: data[off..off + 256].to_vec(),
                ..Default::default()
            };
            edit(&mut x);
            x
        })
        .collect()
}

#[test]
fn c64_d64_round_trip_damage_and_zones() {
    let geo = disk::known("c64-1541").unwrap().geometry;
    assert_eq!(geo.bytes(), 174_848);
    let data = Rng(21).bytes(geo.bytes() as usize);
    let id = [0x41, 0x42];
    // Track 5 sector 3: bad data checksum. Track 18 sector 0: no data
    // block. Track 20 sector 4: header checksum wrong (never found).
    // Track 30 sector 2: bad in revolution 0 only. Track 10: written at
    // the speed of zone 0 instead of zone 3. Track 25 sector 7: weak.
    let damage = |s: &mut SynthSector| match (s.cyl + 1, s.sector) {
        (5, 3) => s.bad_crc = true,
        (18, 0) => s.no_data = true,
        (20, 4) => s.bad_id = true,
        (25, 7) => s.weak = Some(40..60),
        _ => {}
    };
    let mut fl = Vec::new();
    for track in 1..=35u8 {
        let zone_cell = c64::zone_cell_ns(c64::zone(track));
        let cell = if track == 10 { 4000.0 } else { zone_cell };
        let total = synth::c64_cells_per_rev(track);
        let revs: Vec<CellTrack> = (0..2)
            .map(|rev| {
                let secs = c64_sectors(&geo, &data, track, &|s| {
                    damage(s);
                    if (s.cyl + 1, s.sector) == (30, 2) && rev == 0 {
                        s.bad_crc = true;
                    }
                });
                synth::c64_track(&secs, id, total)
            })
            .collect();
        fl.push(revs_to_flux(
            &revs,
            cell,
            track - 1,
            0,
            100 + u64::from(track),
        ));
    }
    let input = scp_input(&fl);
    let d = decode_input(&input, &DecodeOptions::default());
    let l = d.layout.as_ref().unwrap();
    assert_eq!(l.name, "Commodore 1541 170K, 35 tracks (.d64)");
    assert_eq!(l.geometry, geo);
    let img = d.image.as_ref().unwrap();
    let damaged = [(5u16, 3u8), (18, 0), (20, 4), (25, 7)];
    for t in 1..=35u16 {
        for s in 0..geo.sectors_on(t - 1) {
            let k = slot_of(&geo, t - 1, 0, s);
            if damaged.contains(&(t, s)) {
                continue;
            }
            assert_eq!(img.slots[k], SectorStatus::Good, "{t}/{s}");
            assert_eq!(
                img.data[k * 256..(k + 1) * 256],
                data[k * 256..(k + 1) * 256]
            );
        }
    }
    let st = |t: u16, s: u8| img.slots[slot_of(&geo, t - 1, 0, s)];
    assert_eq!(st(5, 3), SectorStatus::Bad);
    assert_eq!(st(18, 0), SectorStatus::NoData);
    assert_eq!(st(20, 4), SectorStatus::Missing);
    assert_eq!(st(25, 7), SectorStatus::Weak);
    let s30 = d
        .disk
        .sectors
        .iter()
        .find(|s| (s.cyl, s.sector) == (29, 2))
        .unwrap();
    assert_eq!((s30.status, s30.rev), (SectorStatus::Good, Some(1)));
    // The bad sector's data is right, only its checksum is not.
    let k = slot_of(&geo, 4, 0, 3) * 256;
    assert_eq!(img.data[k..k + 256], data[k..k + 256]);
    // Data rates follow the zones (the slow track 10 at 250 kbit/s).
    let r = d.report();
    let rate = |c: u8| {
        r.tracks
            .iter()
            .find(|t| t.cyl == c)
            .unwrap()
            .data_rate_kbps
            .unwrap()
    };
    assert!((rate(0) - 307.7 / 1.015).abs() < 8.0, "{}", rate(0));
    assert!((rate(9) - 250.0 / 1.015).abs() < 8.0, "{}", rate(9));
    assert!((rate(34) - 250.0 / 1.015).abs() < 8.0, "{}", rate(34));
    assert_eq!(r.tracks[19].missing, 1);
    // D64 with error bytes (auto: there are bad sectors).
    let f = container::write(img, Encoding::C64Gcr, Container::D64, ErrorInfo::Auto, "x").unwrap();
    assert_eq!(f.bytes.len(), 175_531);
    assert!(f.error_info);
    let err = |t: u16, s: u8| f.bytes[174_848 + slot_of(&geo, t - 1, 0, s)];
    assert_eq!(
        (err(1, 0), err(5, 3), err(18, 0), err(20, 4), err(25, 7)),
        (1, 5, 4, 2, 5)
    );
    assert_eq!(f.map.last().unwrap().status, MapStatus::Good);
    assert_eq!(f.map.iter().map(|m| m.size).sum::<u64>(), 175_531);
    let f = container::write(img, Encoding::C64Gcr, Container::D64, ErrorInfo::Never, "x").unwrap();
    assert_eq!(f.bytes, img.data);
    // Not a Macintosh disk.
    assert!(
        container::write(img, Encoding::C64Gcr, Container::Dc42, ErrorInfo::Auto, "x").is_err()
    );
    // Forced format and encoding give the same.
    let forced = DecodeOptions {
        encoding: Some(Encoding::C64Gcr),
        geometry: Some(geo),
        ..Default::default()
    };
    let d2 = decode_input(&input, &forced);
    assert_eq!(d2.image.as_ref().unwrap().data, img.data);
}

#[test]
fn c64_g64_forty_tracks() {
    let geo = disk::known("c64-1541-40").unwrap().geometry;
    assert_eq!(geo.bytes(), 196_608);
    let data = Rng(22).bytes(geo.bytes() as usize);
    let tracks: Vec<(u8, Vec<u8>, u8)> = (1..=40u8)
        .map(|t| {
            let secs = c64_sectors(&geo, &data, t, &|_| {});
            let mut ct = synth::c64_track(&secs, [0x30, 0x31], synth::c64_cells_per_rev(t));
            // Rotate so a sector straddles the end of the revolution.
            ct.cells.rotate_left(3000);
            ((t - 1) * 2, ct.cells, c64::zone(t))
        })
        .collect();
    let g = g64::G64::parse(synth::write_g64(&tracks)).unwrap();
    let d = decode_input(
        &Input::Flux(InputKind::G64, Box::new(g)),
        &DecodeOptions::default(),
    );
    assert_eq!(
        d.layout.as_ref().unwrap().name,
        "Commodore 1541 192K, 40 tracks (.d64)"
    );
    let img = d.image.as_ref().unwrap();
    assert_eq!(img.data, data);
    assert!(img.slots.iter().all(|s| *s == SectorStatus::Good));
    let r = d.report();
    // Half tracks: physical cylinder 2 is track 2.
    assert_eq!(r.tracks[1].cyl, 2);
    assert_eq!(r.tracks[1].good, 21);
    assert!((r.tracks[0].data_rate_kbps.unwrap() - 307.7).abs() < 1.0);
    let f = container::write(
        img,
        Encoding::C64Gcr,
        Container::D64,
        ErrorInfo::Always,
        "x",
    )
    .unwrap();
    assert_eq!(f.bytes.len(), 197_376);
    assert!(f.bytes[196_608..].iter().all(|&b| b == 1));
}

/// Macintosh tracks for an image, in physical (interleaved) order.
fn mac_sectors(
    geo: &Geometry,
    data: &[u8],
    tags: &[u8],
    cyl: u8,
    head: u8,
    edit: &dyn Fn(&mut SynthSector),
) -> Vec<SynthSector> {
    let n = geo.sectors_on(u16::from(cyl));
    mac::interleave(n)
        .into_iter()
        .map(|s| {
            let k = slot_of(geo, u16::from(cyl), head, s);
            let mut x = SynthSector {
                cyl,
                head,
                sector: s,
                size_code: 2,
                data: data[k * 512..(k + 1) * 512].to_vec(),
                tags: tags[k * 12..(k + 1) * 12].to_vec(),
                ..Default::default()
            };
            edit(&mut x);
            x
        })
        .collect()
}

#[test]
fn mac_800_round_trip_vote_tags_and_dc42() {
    let geo = disk::known("mac-800").unwrap().geometry;
    assert_eq!(geo.bytes(), 819_200);
    let data = Rng(31).bytes(geo.bytes() as usize);
    let tags = Rng(32).bytes(geo.slots() * 12);
    // (3, 1, 5): bad checksum on every read. (20, 0, 2): a different bit
    // error in each of three revolutions (votes right). (50, 1, 7): no
    // data field. Cylinder 40: written at zone 0 speed.
    let damage = |s: &mut SynthSector| match (s.cyl, s.head, s.sector) {
        (3, 1, 5) => s.bad_crc = true,
        (50, 1, 7) => s.no_data = true,
        _ => {}
    };
    let mut fl = Vec::new();
    for c in 0..80u8 {
        for h in 0..2u8 {
            let mut total = synth::mac_cells_per_rev(u16::from(c));
            if c == 40 {
                total = synth::mac_cells_per_rev(0);
            }
            let revs: Vec<CellTrack> = (0..3)
                .map(|rev| {
                    let secs = mac_sectors(&geo, &data, &tags, c, h, &|s| {
                        damage(s);
                        if (s.cyl, s.head, s.sector) == (20, 0, 2) {
                            s.crc_of = Some(s.data.clone());
                            s.data[rev * 150 + 7] ^= 1 << rev;
                        }
                    });
                    synth::mac_track(&secs, 0x22, total)
                })
                .collect();
            let seed = 300 + u64::from(c) * 2 + u64::from(h);
            fl.push(revs_to_flux(&revs, mac::CELL_NS, c, h, seed));
        }
    }
    let input = scp_input(&fl);
    let d = decode_input(&input, &DecodeOptions::default());
    let l = d.layout.as_ref().unwrap();
    assert_eq!(l.name, "Macintosh / Apple IIgs 800K GCR (double sided)");
    let img = d.image.as_ref().unwrap();
    let bad = slot_of(&geo, 3, 1, 5);
    let voted = slot_of(&geo, 20, 0, 2);
    let nodata = slot_of(&geo, 50, 1, 7);
    for k in 0..geo.slots() {
        let want = match k {
            _ if k == bad => SectorStatus::Bad,
            _ if k == voted => SectorStatus::Voted,
            _ if k == nodata => SectorStatus::NoData,
            _ => SectorStatus::Good,
        };
        assert_eq!(img.slots[k], want, "slot {k}");
        if k != nodata {
            assert_eq!(
                img.data[k * 512..(k + 1) * 512],
                data[k * 512..(k + 1) * 512],
                "{k}"
            );
            assert_eq!(
                img.tags[k * 12..(k + 1) * 12],
                tags[k * 12..(k + 1) * 12],
                "{k}"
            );
        }
    }
    let r = d.report();
    let tr = |c: u8, h: u8| r.tracks.iter().find(|t| (t.cyl, t.head) == (c, h)).unwrap();
    // Zone speeds: the cell is the same, the rotation speed differs.
    assert!((tr(0, 0).rpm.unwrap() - 394.0 / 1.015).abs() < 3.0);
    assert!((tr(79, 1).rpm.unwrap() - 590.0 / 1.015).abs() < 5.0);
    assert!((tr(70, 0).data_rate_kbps.unwrap() - 500.0 / 1.015).abs() < 10.0);
    assert_eq!(tr(40, 0).good, 10);
    // DiskCopy 4.2.
    let f = container::write(
        img,
        Encoding::MacGcr,
        Container::Dc42,
        ErrorInfo::Auto,
        "Disk",
    )
    .unwrap();
    let b = &f.bytes;
    assert_eq!(b.len(), 84 + 819_200 + 19_200);
    assert_eq!(&b[..5], b"\x04Disk");
    let be = |o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    assert_eq!((be(0x40), be(0x44)), (819_200, 19_200));
    assert_eq!(be(0x48), container::dc42_checksum(&img.data));
    assert_eq!(be(0x4C), container::dc42_checksum(&img.tags[12..]));
    assert_eq!(&b[0x50..0x54], &[1, 0x22, 1, 0]);
    assert_eq!(&b[84..84 + 819_200], &img.data[..]);
    // The map follows the container: the bad sector's data and tags.
    let at = |pos: u64| {
        f.map
            .iter()
            .find(|m| m.pos <= pos && pos < m.pos + m.size)
            .unwrap()
            .status
    };
    assert_eq!(at(0), MapStatus::Good);
    assert_eq!(at(84 + bad as u64 * 512), MapStatus::Bad);
    assert_eq!(at(84 + 819_200 + bad as u64 * 12), MapStatus::Bad);
    assert_eq!(at(84 + 819_200 + voted as u64 * 12), MapStatus::Good);
    assert_eq!(f.map.iter().map(|m| m.size).sum::<u64>(), b.len() as u64);
}

#[test]
fn mac_400_from_hfe() {
    let geo = disk::known("mac-400").unwrap().geometry;
    let data = Rng(33).bytes(geo.bytes() as usize);
    let tags = vec![0u8; geo.slots() * 12];
    let tracks: Vec<Vec<Vec<u8>>> = (0..80u8)
        .map(|c| {
            let secs = mac_sectors(&geo, &data, &tags, c, 0, &|_| {});
            vec![synth::mac_track(&secs, 0x02, synth::mac_cells_per_rev(u16::from(c))).cells]
        })
        .collect();
    let h = hfe::Hfe::parse(synth::write_hfe(&tracks, 250, 0, 0xFF)).unwrap();
    let d = decode_input(
        &Input::Flux(InputKind::Hfe, Box::new(h)),
        &DecodeOptions::default(),
    );
    assert_eq!(
        d.layout.as_ref().unwrap().name,
        "Macintosh 400K GCR (single sided)"
    );
    let img = d.image.as_ref().unwrap();
    assert_eq!(img.data, data);
    let f = container::write(img, Encoding::MacGcr, Container::Dc42, ErrorInfo::Auto, "").unwrap();
    assert_eq!(f.bytes.len(), 84 + 409_600 + 9_600);
    assert_eq!(&f.bytes[0x50..0x52], &[0, 0x02]);
}

#[test]
fn apple2_dos32_thirteen_sectors() {
    let geo = disk::known("apple2-dos32").unwrap().geometry;
    let data = Rng(41).bytes(geo.bytes() as usize);
    let mut fl = Vec::new();
    for t in 0..35u8 {
        let base = usize::from(t) * 13 * 256;
        // A physical skew; the image is in sector number order.
        let secs: Vec<(u8, Vec<u8>)> = (0..13u8)
            .map(|p| {
                let s = (p * 10) % 13;
                let o = base + usize::from(s) * 256;
                (s, data[o..o + 256].to_vec())
            })
            .collect();
        let bad: &[u8] = if t == 17 { &[4] } else { &[] };
        let ct = synth::apple2_13_track(t, &secs, 254, bad, 50_000);
        fl.push(synth::cells_to_flux(&ct, 4000.0, 2, &noisy(50), t, 0));
    }
    let d = decode_input(&scp_input(&fl), &DecodeOptions::default());
    assert_eq!(
        d.layout.as_ref().unwrap().name,
        "Apple II DOS 3.2 116K, 13 sectors (.d13)"
    );
    let img = d.image.as_ref().unwrap();
    let bad = (17 * 13 + 4) * 256;
    assert_eq!(img.data[..bad], data[..bad]);
    assert_eq!(img.data[bad + 256..], data[bad + 256..]);
    assert_eq!(img.slots[bad / 256], SectorStatus::Bad);
    assert_eq!(d.report().tracks[0].encoding, Some(Encoding::Apple2Gcr13));
}

#[test]
fn gcr_hostile_inputs() {
    // Random cells into every GCR scanner.
    let mut rng = Rng(61);
    for n in [0usize, 1, 9, 100, 5000, 70_000] {
        let cells: Vec<u8> = (0..n).map(|_| (rng.next_u64() & 1) as u8).collect();
        let t = BitTrack {
            cells,
            cell_ns: 2000.0,
            ..Default::default()
        };
        let _ = c64::scan(&t);
        let _ = mac::scan(&t);
        let _ = dos32::scan(&t);
    }
    // Real tracks cut and bit-flipped.
    let geo = disk::known("c64-1541").unwrap().geometry;
    let data = Rng(62).bytes(geo.bytes() as usize);
    let c = synth::c64_track(&c64_sectors(&geo, &data, 1, &|_| {}), [1, 2], 61_000);
    let mgeo = disk::known("mac-800").unwrap().geometry;
    let mdata = Rng(63).bytes(mgeo.bytes() as usize);
    let m = synth::mac_track(
        &mac_sectors(&mgeo, &mdata, &vec![0; mgeo.slots() * 12], 0, 0, &|_| {}),
        0x22,
        76_000,
    );
    for ct in [&c, &m] {
        for k in 0..16 {
            let mut cells = ct.cells[..ct.cells.len() * k / 16].to_vec();
            for _ in 0..k * 4 {
                if cells.is_empty() {
                    break;
                }
                let i = (rng.next_u64() as usize) % cells.len();
                cells[i] ^= 1;
            }
            let t = BitTrack {
                cells,
                ..Default::default()
            };
            let _ = c64::scan(&t);
            let _ = mac::scan(&t);
            let _ = dos32::scan(&t);
        }
    }
    // G64 files: truncated, bit-flipped, junk after the signature.
    let g = synth::write_g64(&[(0, c.cells.clone(), 3), (2, c.cells.clone(), 3)]);
    let run = |d: Vec<u8>| {
        if let Ok(f) = g64::G64::parse(d) {
            use crate::track::TrackSource;
            for (cyl, head) in f.tracks() {
                if let Ok(t) = f.read_track(cyl, head) {
                    let _ = disk::decode_track(&t, &DecodeOptions::default());
                }
            }
            let _ = f.details();
        }
    };
    for k in 0..24 {
        run(g[..(g.len() * k / 24).max(1)].to_vec());
    }
    for _ in 0..24 {
        let mut x = g.clone();
        for _ in 0..8 {
            let i = (rng.next_u64() as usize) % x.len().min(1024);
            x[i] ^= 1 << (rng.next_u64() % 8);
        }
        run(x);
    }
    for n in [0usize, 4, 100, 3000] {
        let mut x = b"GCR-1541".to_vec();
        x.extend(Rng(n as u64).bytes(n));
        run(x);
    }
    assert!(g64::G64::parse(b"GCR-1571\0\x54\0\0".to_vec()).is_err());
    // Mac and D32 value decoders on short or junk input.
    let _ = mac::decode(&[]);
    let _ = mac::decode(&[0xFF; 10]);
    assert!(!mac::verify(&[0; 10]));
    let _ = dos32::decode_values(&[]);
    let _ = dos32::postnibble(&[]);
}
