// SPDX-License-Identifier: GPL-3.0-or-later
//! Greaseweazle's `gw convert` as a black-box oracle (`tests/oracle.sh`).
//!
//! 1. Flux files gw made from random sector images (SCP, HFE v1, HFE v3,
//!    KryoFlux) must decode to the source image byte for byte, with the
//!    format inferred (no `--format`).
//! 2. Flux files our synthesizer writes must be read by gw back to the
//!    source image (when `DS_FLUX_GW` names the gw program).
//!
//! Runs when `DS_FLUX_FIXTURE` names the fixture folder; skipped otherwise.

use std::path::{Path, PathBuf};
use std::process::Command;

use drivesalvage_flux::disk::{known, known_order, DecodeOptions};
use drivesalvage_flux::synth::{self, Noise, Rng, SynthSector};
use drivesalvage_flux::Encoding;

fn fixture() -> Option<PathBuf> {
    match std::env::var_os("DS_FLUX_FIXTURE") {
        Some(d) => Some(PathBuf::from(d)),
        None => {
            eprintln!("skipped: set DS_FLUX_FIXTURE (see tests/oracle.sh)");
            None
        }
    }
}

fn decode(p: &Path, key: &str) -> drivesalvage_flux::disk::Decoded {
    let input = drivesalvage_flux::open(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    // Only the sector order (which inference cannot know) is given.
    let opts = DecodeOptions {
        order: known_order(key),
        ..Default::default()
    };
    drivesalvage_flux::decode(&input, &opts, &|| false, &mut |_, _| {}).unwrap()
}

#[test]
fn gw_made_flux_decodes_to_the_source() {
    let Some(dir) = fixture() else { return };
    let cases = std::fs::read_to_string(dir.join("cases.tsv")).unwrap();
    let mut failed = Vec::new();
    let mut n = 0;
    for line in cases.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let (name, key, src, input) = (f[0], f[1], f[2], f[3]);
        let want = std::fs::read(src).unwrap();
        let d = decode(Path::new(input), key);
        let k = known(key).unwrap();
        let r = d.report();
        let t = r.totals.clone().unwrap_or_default();
        let ok = d
            .layout
            .as_ref()
            .is_some_and(|l| l.geometry == k.geometry && l.encoding == k.encoding)
            && d.image.as_ref().is_some_and(|i| i.data == want)
            && t.good + t.voted == t.sectors;
        eprintln!(
            "{name:<28} {:<40} good {}/{} {}",
            d.layout.as_ref().map_or("-".into(), |l| l.name.clone()),
            t.good + t.voted,
            t.sectors,
            if ok { "ok" } else { "FAIL" }
        );
        if !ok {
            failed.push(name.to_string());
        }
        n += 1;
    }
    assert!(n > 0);
    assert!(failed.is_empty(), "failed: {failed:?}");
}

fn gw() -> Option<PathBuf> {
    std::env::var_os("DS_FLUX_GW").map(PathBuf::from)
}

fn gw_convert(gw: &Path, fmt: &str, input: &Path, out: &Path) -> Vec<u8> {
    let _ = std::fs::remove_file(out);
    let o = Command::new(gw)
        .arg("convert")
        .arg(format!("--format={fmt}"))
        .arg(input)
        .arg(out)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "gw: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    eprintln!(
        "gw {}: {}",
        input.display(),
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .last()
            .unwrap_or("")
    );
    std::fs::read(out).unwrap()
}

#[test]
fn gw_reads_our_flux() {
    let Some(dir) = fixture() else { return };
    let Some(gw) = gw() else {
        eprintln!("skipped: set DS_FLUX_GW to the gw program");
        return;
    };
    let dir = dir.join("ours");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("kf")).unwrap();
    let noise = Noise {
        jitter: 0.05,
        drift: 0.01,
        speed: 1.01,
        seed: 3,
    };
    // PC 1.44M: SCP, HFE and KryoFlux.
    let geo = known("pc-1440").unwrap().geometry;
    let data = Rng(77).bytes(geo.bytes() as usize);
    let mut flux = Vec::new();
    let mut cells = Vec::new();
    for c in 0..80u8 {
        let mut sides = Vec::new();
        for h in 0..2u8 {
            let base = (usize::from(c) * 2 + usize::from(h)) * 18 * 512;
            let secs: Vec<SynthSector> = (0..18u8)
                .map(|s| SynthSector {
                    cyl: c,
                    head: h,
                    sector: s + 1,
                    size_code: 2,
                    data: data[base + usize::from(s) * 512..base + usize::from(s + 1) * 512]
                        .to_vec(),
                    ..Default::default()
                })
                .collect();
            let ct = synth::ibm_track(
                Encoding::IbmMfm,
                &secs,
                84,
                synth::cells_per_rev(500.0, 300.0),
            );
            let f = synth::cells_to_flux(&ct, 1000.0, 2, &noise, c, h);
            std::fs::write(
                dir.join(format!("kf/track{c:02}.{h}.raw")),
                synth::write_kryoflux(&f),
            )
            .unwrap();
            flux.push(f);
            sides.push(ct.cells);
        }
        cells.push(sides);
    }
    std::fs::write(dir.join("pc.scp"), synth::write_scp(&flux)).unwrap();
    std::fs::write(dir.join("pc.hfe"), synth::write_hfe(&cells, 500, 300, 0)).unwrap();
    for input in ["pc.scp", "pc.hfe", "kf/track00.0.raw"] {
        let got = gw_convert(&gw, "ibm.1440", &dir.join(input), &dir.join("out.img"));
        assert!(got == data, "gw read {input} differently");
    }
    // Amiga 880K: SCP.
    let data = Rng(78).bytes(901_120);
    let mut flux = Vec::new();
    for t in 0..160usize {
        let ct = synth::amiga_track(
            (t / 2) as u8,
            (t % 2) as u8,
            &data[t * 5632..(t + 1) * 5632],
            &[],
            &[],
            synth::cells_per_rev(250.0, 300.0),
        );
        flux.push(synth::cells_to_flux(
            &ct,
            2000.0,
            2,
            &noise,
            (t / 2) as u8,
            (t % 2) as u8,
        ));
    }
    std::fs::write(dir.join("amiga.scp"), synth::write_scp(&flux)).unwrap();
    let got = gw_convert(
        &gw,
        "amiga.amigados",
        &dir.join("amiga.scp"),
        &dir.join("out.adf"),
    );
    assert!(got == data, "gw read amiga.scp differently");
    // Commodore 1541, 40 tracks: SCP at the zone rates.
    let geo = known("c64-1541-40").unwrap().geometry;
    let data = Rng(79).bytes(geo.bytes() as usize);
    let mut flux = Vec::new();
    for c in 0..40u8 {
        let t = c + 1;
        let base = geo.track_base(u16::from(c), 0);
        let secs: Vec<SynthSector> = (0..geo.sectors_on(u16::from(c)))
            .map(|s| SynthSector {
                cyl: c,
                sector: s,
                size_code: 1,
                data: data[(base + usize::from(s)) * 256..(base + usize::from(s) + 1) * 256]
                    .to_vec(),
                ..Default::default()
            })
            .collect();
        let ct = synth::c64_track(&secs, [0x41, 0x42], synth::c64_cells_per_rev(t));
        let cell = drivesalvage_flux::c64::zone_cell_ns(drivesalvage_flux::c64::zone(t));
        flux.push(synth::cells_to_flux(&ct, cell, 2, &noise, c, 0));
    }
    std::fs::write(dir.join("c64.scp"), synth::write_scp(&flux)).unwrap();
    let got = gw_convert(
        &gw,
        "commodore.1541",
        &dir.join("c64.scp"),
        &dir.join("out.d64"),
    );
    assert!(got == data, "gw read c64.scp differently");
    // Macintosh 800K with zero tags: SCP at the zone speeds.
    let geo = known("mac-800").unwrap().geometry;
    let data = Rng(80).bytes(geo.bytes() as usize);
    let mut flux = Vec::new();
    for c in 0..80u8 {
        for h in 0..2u8 {
            let base = geo.track_base(u16::from(c), h);
            let secs: Vec<SynthSector> =
                drivesalvage_flux::mac::interleave(geo.sectors_on(u16::from(c)))
                    .into_iter()
                    .map(|s| {
                        let k = base + usize::from(s);
                        SynthSector {
                            cyl: c,
                            head: h,
                            sector: s,
                            size_code: 2,
                            data: data[k * 512..(k + 1) * 512].to_vec(),
                            ..Default::default()
                        }
                    })
                    .collect();
            let ct = synth::mac_track(&secs, 0x22, synth::mac_cells_per_rev(u16::from(c)));
            flux.push(synth::cells_to_flux(
                &ct,
                drivesalvage_flux::mac::CELL_NS,
                2,
                &noise,
                c,
                h,
            ));
        }
    }
    std::fs::write(dir.join("mac.scp"), synth::write_scp(&flux)).unwrap();
    let got = gw_convert(&gw, "mac.800", &dir.join("mac.scp"), &dir.join("out.img"));
    assert!(got == data, "gw read mac.scp differently");
}
