// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end acceptance tests: logical image -> synthetic raw dump -> reconstruction.
//!
//! Provenance: our own tests; all data comes from the crate's deterministic generator.

use std::time::Instant;

use drivesalvage_nand::bch::{BchParams, BitOrder};
use drivesalvage_nand::dump::{parse_metadata, Dump};
use drivesalvage_nand::layout::{Geometry, Interleave, PageLayout, UnitOrder};
use drivesalvage_nand::prng::SplitMix64;
use drivesalvage_nand::reconstruct::{reconstruct, Descramble, Mapping, ReconstructConfig};
use drivesalvage_nand::scramble::{Lfsr32, Scrambler, SeedBy, DEFAULT_LFSR_MASK};
use drivesalvage_nand::synth::{generate, logical_image, ErrorModel, SynthConfig};
use drivesalvage_nand::xorkey::EstimateOptions;

/// 2 chips x 1 die x 2 planes x 16 blocks x 32 pages of 2048 + 64 bytes: 4.3 MB.
fn geometry() -> Geometry {
    Geometry {
        chips: 2,
        dies_per_chip: 1,
        planes_per_die: 2,
        blocks_per_plane: 16,
        pages_per_block: 32,
        page_size: 2048,
        spare_size: 64,
    }
}

fn config(
    g: Geometry,
    layout: PageLayout,
    scrambler: Scrambler,
    errors: ErrorModel,
) -> SynthConfig {
    SynthConfig {
        geometry: g,
        layout,
        interleave: Interleave::default(),
        scrambler,
        rewrites: 400,
        first_seq: 1000,
        seed: 0xD5_0005,
        errors,
    }
}

fn within_t() -> ErrorModel {
    ErrorModel {
        correctable_chunk_rate: 0.3,
        max_correctable: 0,
        uncorrectable_pages: 0,
        beyond_extra: 0,
    }
}

fn random_key(len: usize, seed: u64) -> Vec<u8> {
    let mut key = vec![0u8; len];
    SplitMix64::new(seed).fill_bytes(&mut key);
    key
}

#[test]
fn within_t_static_key_estimated_is_byte_identical() {
    let g = geometry();
    let layout = PageLayout::interleaved(&g, 4, 512, 2, BchParams::new(13, 8)).unwrap();
    let image = logical_image(1200, 2048, 0.3, 11);
    let key = random_key(2048, 12);
    let cfg = config(g, layout, Scrambler::StaticKey(key.clone()), within_t());

    let t0 = Instant::now();
    let synth = generate(&image, &cfg).unwrap();
    let t1 = Instant::now();
    let rc = ReconstructConfig {
        descramble: Descramble::EstimateStatic(EstimateOptions::default()),
        ..ReconstructConfig::default()
    };
    let out = reconstruct(&synth.dump, &rc).unwrap();
    eprintln!(
        "generate {:?}, reconstruct {:?} for {} dump bytes",
        t1 - t0,
        t1.elapsed(),
        synth.dump.bytes().len()
    );
    eprint!("{}", out.report.summary());

    assert!(out.image == image, "image differs");
    let r = &out.report;
    assert_eq!(r.key_estimates.len(), 1);
    assert_eq!(r.key_estimates[0].key, key);
    assert!(r.key_estimates[0].confidence > 0.99);
    assert!(r.uncorrectable.is_empty());
    assert!(r.missing.is_empty() && r.uncorrectable_logical.is_empty());
    assert_eq!(r.corrected_bits, synth.truth.correctable_bits);
    assert_eq!(r.corrected_chunks, synth.truth.correctable_chunks);
    assert_eq!(r.stale_copies, 400);
    assert_eq!(r.programmed_pages, 1600);
    assert_eq!(r.erased_pages, g.total_pages() - 1600);
    assert!(r.unattributed_pages.is_empty());
}

#[test]
fn beyond_t_pages_are_reported_exactly() {
    let g = geometry();
    let layout = PageLayout::interleaved(&g, 4, 512, 2, BchParams::new(13, 8)).unwrap();
    let image = logical_image(1200, 2048, 0.3, 21);
    let scrambler = Scrambler::Lfsr(Lfsr32 {
        mask: DEFAULT_LFSR_MASK,
        seed_base: 0x5EED,
        seed_by: SeedBy::AbsolutePage,
    });
    let errors = ErrorModel {
        uncorrectable_pages: 30,
        beyond_extra: 3,
        ..within_t()
    };
    let synth = generate(&image, &config(g, layout, scrambler.clone(), errors)).unwrap();
    let truth = &synth.truth;
    assert!(!truth.uncorrectable_lpns.is_empty());

    let rc = ReconstructConfig {
        descramble: Descramble::Known(scrambler),
        ..ReconstructConfig::default()
    };
    let out = reconstruct(&synth.dump, &rc).unwrap();
    let r = &out.report;
    assert_eq!(r.uncorrectable_page_indices(), truth.uncorrectable_pages);
    assert!(r
        .uncorrectable
        .iter()
        .all(|u| u.chunks.len() == 1 && u.record.is_some()));
    assert_eq!(r.uncorrectable_logical, truth.uncorrectable_lpns);
    assert!(r.missing.is_empty());
    for lpn in 0..1200usize {
        let got = &out.image[lpn * 2048..(lpn + 1) * 2048];
        let want = &image[lpn * 2048..(lpn + 1) * 2048];
        let bad = truth.uncorrectable_lpns.contains(&(lpn as u32));
        assert_eq!(got != want, bad, "logical page {lpn}");
    }
}

#[test]
fn lfsr_seeded_per_page_in_block_is_estimated() {
    let g = geometry();
    let layout = PageLayout::interleaved(&g, 4, 512, 2, BchParams::new(13, 8)).unwrap();
    let image = logical_image(1200, 2048, 0.4, 31);
    let scrambler = Scrambler::Lfsr(Lfsr32 {
        mask: DEFAULT_LFSR_MASK,
        seed_base: 0xABCD,
        seed_by: SeedBy::PageInBlock,
    });
    let synth = generate(&image, &config(g, layout, scrambler, within_t())).unwrap();
    let rc = ReconstructConfig {
        descramble: Descramble::EstimatePageInBlock(EstimateOptions::default()),
        ..ReconstructConfig::default()
    };
    let out = reconstruct(&synth.dump, &rc).unwrap();
    assert_eq!(out.report.key_estimates.len(), 32);
    assert!(out.image == image, "image differs");
}

#[test]
fn grouped_lsb_first_static_mapping_multi_die() {
    // 2 chips x 2 dies x 2 planes x 8 blocks x 16 pages; grouped layout, LSB-first
    // ECC bits, no FTL rewrites, planes striped first.
    let g = Geometry {
        chips: 2,
        dies_per_chip: 2,
        planes_per_die: 2,
        blocks_per_plane: 8,
        pages_per_block: 16,
        page_size: 2048,
        spare_size: 64,
    };
    let ecc = BchParams {
        bit_order: BitOrder::LsbFirst,
        ..BchParams::new(13, 8)
    };
    let layout = PageLayout::grouped(&g, 4, 512, 2, ecc).unwrap();
    let image = logical_image(900, 2048, 0.2, 41);
    let interleave = Interleave {
        order: UnitOrder::PlaneFirst,
    };
    let cfg = SynthConfig {
        interleave,
        rewrites: 0,
        ..config(g, layout, Scrambler::None, within_t())
    };
    let synth = generate(&image, &cfg).unwrap();

    // Split into per-chip images and rebuild the container from them and its
    // metadata text, as a CLI would.
    let per_chip = g.pages_per_chip() * g.raw_page_size();
    let chips: Vec<Vec<u8>> = synth
        .dump
        .bytes()
        .chunks(per_chip)
        .map(|c| c.to_vec())
        .collect();
    let (g2, l2) = parse_metadata(&synth.dump.metadata_text()).unwrap();
    let dump = Dump::from_chip_images(g2, l2, &chips).unwrap();

    let rc = ReconstructConfig {
        interleave,
        mapping: Mapping::Static,
        logical_pages: Some(900),
        ..ReconstructConfig::default()
    };
    let out = reconstruct(&dump, &rc).unwrap();
    assert!(out.image == image, "image differs");
    assert!(out.report.missing.is_empty());

    // The FTL records agree with the static mapping.
    let ftl = reconstruct(&dump, &ReconstructConfig::default()).unwrap();
    assert!(ftl.image == image);

    // The wrong interleave scrambles the page order.
    let wrong = ReconstructConfig {
        interleave: Interleave {
            order: UnitOrder::ChipFirst,
        },
        ..rc
    };
    assert!(reconstruct(&dump, &wrong).unwrap().image != image);
}

#[test]
fn large_sector_t40_with_missing_pages() {
    // 1 KiB sectors with BCH(m=14, t=40): 70 parity bytes per sector.
    let g = Geometry {
        chips: 1,
        dies_per_chip: 1,
        planes_per_die: 2,
        blocks_per_plane: 8,
        pages_per_block: 16,
        page_size: 4096,
        spare_size: 296,
    };
    let layout = PageLayout::grouped(&g, 4, 1024, 4, BchParams::new(14, 40)).unwrap();
    let image = logical_image(150, 4096, 0.3, 51);
    let errors = ErrorModel {
        correctable_chunk_rate: 0.1,
        max_correctable: 0,
        uncorrectable_pages: 4,
        beyond_extra: 0,
    };
    let cfg = SynthConfig {
        rewrites: 60,
        ..config(
            g,
            layout,
            Scrambler::StaticKey(random_key(4096, 52)),
            errors,
        )
    };
    let synth = generate(&image, &cfg).unwrap();
    let rc = ReconstructConfig {
        descramble: Descramble::EstimateStatic(EstimateOptions::default()),
        logical_pages: Some(160),
        fill: 0xEE,
        ..ReconstructConfig::default()
    };
    let out = reconstruct(&synth.dump, &rc).unwrap();
    let r = &out.report;
    assert_eq!(
        r.uncorrectable_page_indices(),
        synth.truth.uncorrectable_pages
    );
    assert_eq!(r.uncorrectable_logical, synth.truth.uncorrectable_lpns);
    assert_eq!(r.missing, (150..160).collect::<Vec<u32>>());
    assert!(out.image[150 * 4096..].iter().all(|&b| b == 0xEE));
    for lpn in 0..150usize {
        let same = out.image[lpn * 4096..(lpn + 1) * 4096] == image[lpn * 4096..(lpn + 1) * 4096];
        assert_eq!(
            !same,
            synth.truth.uncorrectable_lpns.contains(&(lpn as u32))
        );
    }
}
