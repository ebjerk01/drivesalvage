// SPDX-License-Identifier: GPL-3.0-or-later
//! Acceptance tests for the sector codec: standard conformance, repair capability and,
//! above all, no false repairs.
//!
//! Provenance: our own tests; all sectors come from the crate's deterministic
//! generator. The conformance checks re-derive the ECMA-130 Annex A check equations
//! with a separately written bitwise GF(2^8) multiply.

use drivesalvage_cdsector::ecc::{self, codewords_of, P_VECTORS};
use drivesalvage_cdsector::layout::{
    FORM1_USER, MODE1_USER, MODE_BYTE, SECTOR_SIZE, SUBMODE_FORM2, SYNC,
};
use drivesalvage_cdsector::scramble::{descramble, scramble};
use drivesalvage_cdsector::synth::{
    c2_for, corrupt_burst, corrupt_random, damage_header, random_sector, Rng,
};
use drivesalvage_cdsector::{
    analyze, build_sector, build_xa_sector, edc, repair, user_data, BitOrder, C2Map, EccStatus,
    EdcStatus, Integrity, Mode, ModeEvidence, Msf, RepairOutcome, Subheader, SyncStatus,
    UnrepairableReason, UnverifiableReason,
};

type Sector = [u8; SECTOR_SIZE];

/// GF(2^8) multiply modulo x^8 + x^4 + x^3 + x^2 + 1, bit by bit (ECMA-130 A.3).
fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            r ^= a;
        }
        let carry = a & 0x80 != 0;
        a <<= 1;
        if carry {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    r
}

fn alpha_pow(k: usize) -> u8 {
    (0..k).fold(1u8, |acc, _| gmul(acc, 2))
}

/// H x V = 0 with H = [[1 ... 1], [a^(n-1) ... a 1]].
fn satisfies_check(v: &[u8]) -> bool {
    let n = v.len();
    let s0 = v.iter().fold(0u8, |a, &x| a ^ x);
    let s1 = v
        .iter()
        .enumerate()
        .fold(0u8, |a, (i, &x)| a ^ gmul(alpha_pow(n - 1 - i), x));
    s0 == 0 && s1 == 0
}

/// Checks the P and Q equations of ECMA-130 A.3 from the word formulas directly.
fn annex_a_holds(s: &Sector) -> bool {
    let b = |word: usize, plane: usize| s[12 + 2 * word + plane];
    for plane in 0..2 {
        for np in 0..43 {
            let v: Vec<u8> = (0..26).map(|mp| b(43 * mp + np, plane)).collect();
            if !satisfies_check(&v) {
                return false;
            }
        }
        for nq in 0..26 {
            let mut v: Vec<u8> = (0..43)
                .map(|mq| b((44 * mq + 43 * nq) % 1118, plane))
                .collect();
            v.push(b(43 * 26 + nq, plane));
            v.push(b(44 * 26 + nq, plane));
            if !satisfies_check(&v) {
                return false;
            }
        }
    }
    true
}

fn header_zeroed(s: &Sector) -> Sector {
    let mut v = *s;
    v[12..16].fill(0);
    v
}

#[test]
fn built_sectors_conform_to_ecma130() {
    for seed in 0..3u64 {
        let s = random_sector(&mut Rng::new(seed), Mode::Mode1, 16 + seed as i32);
        assert_eq!(s[..12], SYNC);
        assert_eq!(s[12..16], [0x00, 0x02, 0x16 + seed as u8, 0x01]);
        assert!(annex_a_holds(&s));
        // 14.3: the codeword over bytes 0..2068 is divisible by P(x).
        assert_eq!(edc::edc(&s[..2068]), 0);
        assert!(s[2068..2076].iter().all(|&b| b == 0));
        // A Mode 1 header is covered by the ECC: a different address changes parity.
        assert!(!annex_a_holds(&header_zeroed(&s)));

        let f1 = random_sector(&mut Rng::new(seed), Mode::Mode2Form1, 16);
        assert!(annex_a_holds(&header_zeroed(&f1)));
        assert!(!annex_a_holds(&f1));
        assert_eq!(edc::edc(&f1[16..2076]), 0);
        let f2 = random_sector(&mut Rng::new(seed), Mode::Mode2Form2, 16);
        assert_eq!(edc::edc(&f2[16..2352]), 0);
        assert_eq!(f2[16..20], f2[20..24]);
        assert_ne!(f2[18] & SUBMODE_FORM2, 0);
    }
}

#[test]
fn all_zero_form1_body_is_a_valid_codeword() {
    // Known answer from linearity: zero subheader and data give EDC 0 (zero
    // polynomial) and zero parity (the zero vector is a codeword).
    let msf = Msf::from_lba(1000).unwrap();
    let s = build_xa_sector(msf, Subheader::default(), &[0u8; 2048], true).unwrap();
    assert!(s[16..].iter().all(|&b| b == 0));
    let info = analyze(&s);
    assert_eq!(info.mode, Some(Mode::Mode2Form1));
    assert_eq!(info.integrity, Integrity::Verified);
    // The same body under mode byte 0 is Mode 0, not Form 1.
    let z = build_sector(Mode::Mode0, msf, &[]).unwrap();
    assert_eq!(analyze(&z).mode, Some(Mode::Mode0));
    assert_eq!(analyze(&z).integrity, Integrity::Verified);
}

#[test]
fn every_mode_round_trips() {
    for (i, &mode) in Mode::ALL.iter().enumerate() {
        for seed in 0..4u64 {
            let lba = 1000 + 37 * i as i32 + seed as i32;
            let s = random_sector(&mut Rng::new(seed * 10 + i as u64), mode, lba);
            let info = analyze(&s);
            assert_eq!(info.mode, Some(mode), "{mode} seed {seed}");
            assert_eq!(info.sync, SyncStatus::Exact);
            assert_eq!(info.msf, Msf::from_lba(lba));
            assert_eq!(info.mode_byte, mode.mode_byte());
            let (edc_want, ecc_want, integrity) = match mode {
                Mode::Mode1 | Mode::Mode2Form1 => {
                    (EdcStatus::Ok, EccStatus::Clean, Integrity::Verified)
                }
                Mode::Mode2Form2 => (EdcStatus::Ok, EccStatus::NotApplicable, Integrity::Verified),
                Mode::Mode0 => (
                    EdcStatus::NotApplicable,
                    EccStatus::NotApplicable,
                    Integrity::Verified,
                ),
                Mode::Mode2Formless => (
                    EdcStatus::NotApplicable,
                    EccStatus::NotApplicable,
                    Integrity::Unprotected,
                ),
            };
            assert_eq!(
                (info.edc, info.ecc, info.integrity),
                (edc_want, ecc_want, integrity)
            );
            assert_eq!(user_data(&s).len(), mode.user_len());
            assert_eq!(user_data(&s), &s[mode.user_range()]);
            if mode.has_subheader() {
                assert_eq!(info.subheader_copies_match, Some(true));
                assert_eq!(info.subheader.unwrap().is_form2(), mode == Mode::Mode2Form2);
            }
            let mut c = s;
            let want = if mode == Mode::Mode2Formless {
                RepairOutcome::Unverifiable {
                    reason: UnverifiableReason::NoEdc,
                }
            } else {
                RepairOutcome::Clean
            };
            assert_eq!(repair(&mut c, None), want);
            assert_eq!(c, s);
        }
    }
    let msf = Msf::from_lba(0).unwrap();
    assert!(build_sector(Mode::Mode1, msf, &[0u8; 2047]).is_err());
    assert!(build_sector(Mode::Mode0, msf, &[0u8; 1]).is_err());
    assert_eq!(Mode::Mode2Form2.user_len(), 2324);
    assert_eq!(Mode::Mode2Formless.user_len(), 2336);
}

fn expect_repaired(outcome: &RepairOutcome, positions: &[usize]) {
    match outcome {
        RepairOutcome::Repaired {
            positions: got,
            bytes_changed,
            ..
        } => {
            let mut want: Vec<u16> = positions.iter().map(|&p| p as u16).collect();
            want.sort_unstable();
            assert_eq!(got, &want);
            assert_eq!(*bytes_changed, want.len());
        }
        other => panic!("expected Repaired at {positions:?}, got {other:?}"),
    }
}

#[test]
fn single_error_at_every_position_mode1() {
    let orig = random_sector(&mut Rng::new(21), Mode::Mode1, 5000);
    for pos in 0..SECTOR_SIZE {
        let mut s = orig;
        s[pos] ^= (pos % 255 + 1) as u8;
        let out = repair(&mut s, None);
        expect_repaired(&out, &[pos]);
        assert_eq!(s, orig, "byte {pos}");
    }
}

#[test]
fn single_error_at_every_position_form1() {
    let orig = random_sector(&mut Rng::new(22), Mode::Mode2Form1, 6000);
    for pos in 0..SECTOR_SIZE {
        let mut s = orig;
        s[pos] ^= (pos % 253 + 2) as u8;
        let damaged = s;
        let out = repair(&mut s, None);
        if (12..15).contains(&pos) {
            // The Form 1 address is outside EDC and ECC: data verified, header as read.
            assert_eq!(out, RepairOutcome::Clean, "byte {pos}");
            assert_eq!(s, damaged);
        } else {
            expect_repaired(&out, &[pos]);
            assert_eq!(s, orig, "byte {pos}");
        }
    }
}

#[test]
fn two_erasures_in_every_codeword_with_c2() {
    let orig = random_sector(&mut Rng::new(23), Mode::Mode1, 7000);
    let mut rng = Rng::new(24);
    let mut s = orig;
    let mut pos = Vec::new();
    for v in P_VECTORS.iter() {
        for k in rng.distinct(0..26, 2) {
            let p = v[k] as usize;
            s[p] ^= rng.nonzero_byte();
            pos.push(p);
        }
    }
    let damaged = s;
    let c2 = c2_for(&pos, &mut rng, 0);
    let out = repair(&mut s, Some(&c2));
    expect_repaired(&out, &pos);
    assert!(matches!(
        out,
        RepairOutcome::Repaired {
            used_erasures: true,
            ..
        }
    ));
    assert_eq!(s, orig);
    // The same 172 errors without pointers: never a false repair.
    let mut s = damaged;
    let out = repair(&mut s, None);
    if out.is_good() {
        assert_eq!(s, orig);
    } else {
        assert_eq!(s, damaged);
    }
}

#[test]
fn long_burst_needs_c2() {
    // 172 contiguous bytes = 86 words: two per P column in each plane.
    let orig = random_sector(&mut Rng::new(25), Mode::Mode1, 8000);
    let mut rng = Rng::new(26);
    let mut s = orig;
    let pos = corrupt_burst(&mut s, &mut rng, 600, 172);
    let damaged = s;
    let c2 = c2_for(&pos, &mut rng, 30);
    let out = repair(&mut s, Some(&c2));
    expect_repaired(&out, &pos);
    assert_eq!(s, orig);
    let mut s = damaged;
    let out = repair(&mut s, None);
    assert!(!out.is_good(), "{out:?}");
    assert_eq!(s, damaged);
}

/// Four errors on a 2x2 grid: two P columns and two Q diagonals, each holding two
/// errors. No codeword has a single error, so neither direction can start.
fn grid() -> [usize; 4] {
    let at = |r: usize, c: usize| 12 + 2 * (43 * r + c);
    let (a, b, r1, r2) = (5usize, 17usize, 3usize, 11usize);
    let d1 = (r1 + 26 - a) % 26;
    let d2 = (r2 + 26 - a) % 26;
    let x = at(r1, a);
    let y = at(r2, a);
    let u = at((d1 + b) % 26, b);
    let v = at((d2 + b) % 26, b);
    assert_eq!(codewords_of(x).0, codewords_of(y).0);
    assert_eq!(codewords_of(u).0, codewords_of(v).0);
    assert_eq!(codewords_of(x).1, codewords_of(u).1);
    assert_eq!(codewords_of(y).1, codewords_of(v).1);
    [x, y, u, v]
}

#[test]
fn stopping_set_is_reported_and_left_alone() {
    let orig = random_sector(&mut Rng::new(27), Mode::Mode1, 9000);
    let g = grid();
    // Equal error values: S0 = 0 in all four codewords, nothing is even attempted.
    let mut s = orig;
    for p in g {
        s[p] ^= 0x6B;
    }
    let damaged = s;
    assert_eq!(
        repair(&mut s, None),
        RepairOutcome::Unrepairable {
            reason: UnrepairableReason::TooManyErrors { p_bad: 2, q_bad: 2 }
        }
    );
    assert_eq!(s, damaged);
    // Distinct values may miscorrect; whatever happens, never a false repair.
    let mut s = orig;
    for (i, p) in g.into_iter().enumerate() {
        s[p] ^= [0x11, 0x5E, 0xC7, 0x2D][i];
    }
    let damaged = s;
    let out = repair(&mut s, None);
    if out.is_good() {
        assert_eq!(s, orig);
    } else {
        assert_eq!(s, damaged);
    }
    // With the four bytes flagged, every codeword has two erasures.
    let mut s = damaged;
    let c2 = c2_for(&g, &mut Rng::new(0), 0);
    expect_repaired(&repair(&mut s, Some(&c2)), &g);
    assert_eq!(s, orig);
}

#[test]
fn edc_is_the_final_arbiter() {
    let orig = random_sector(&mut Rng::new(28), Mode::Mode1, 10_000);
    // A sector with valid parity over wrong data: the ECC alone would call it clean.
    let mut forged = orig;
    forged[100] ^= 0x01;
    ecc::encode(&mut forged);
    let info = analyze(&forged);
    assert_eq!(info.mode, Some(Mode::Mode1));
    assert_eq!(info.ecc, EccStatus::Clean);
    assert_eq!(info.edc, EdcStatus::Mismatch);
    assert_eq!(info.integrity, Integrity::Damaged);
    let mut s = forged;
    let reject = RepairOutcome::Unrepairable {
        reason: UnrepairableReason::EdcMismatch,
    };
    assert_eq!(repair(&mut s, None), reject);
    assert_eq!(s, forged);
    // One more error: the decoder converges on the forged codeword; EDC refuses it.
    s[777] ^= 0x40;
    let damaged = s;
    assert_eq!(repair(&mut s, None), reject);
    assert_eq!(s, damaged);
}

#[test]
fn form2_is_checked_but_never_repaired() {
    let mut rng = Rng::new(29);
    let orig = random_sector(&mut rng, Mode::Mode2Form2, 11_000);
    let mut s = orig;
    s[1000] ^= 0x20;
    let damaged = s;
    let out = repair(&mut s, None);
    assert_eq!(
        out,
        RepairOutcome::Unrepairable {
            reason: UnrepairableReason::NoEcc
        }
    );
    assert_eq!(s, damaged);
    // Sync and mode byte are restored once the EDC has confirmed the form.
    let mut s = orig;
    s[3] = 0x00;
    s[MODE_BYTE] = 0x41;
    expect_repaired(&repair(&mut s, None), &[3, MODE_BYTE]);
    assert_eq!(s, orig);
    // Without a recorded EDC nothing can be said.
    let mut data = vec![0u8; 2324];
    rng.fill(&mut data);
    let msf = Msf::from_lba(11_001).unwrap();
    let s = build_xa_sector(msf, Subheader::data(true), &data, false).unwrap();
    let info = analyze(&s);
    assert_eq!(info.mode, Some(Mode::Mode2Form2));
    assert_eq!(info.edc, EdcStatus::Absent);
    assert_eq!(info.integrity, Integrity::Unprotected);
    let mut c = s;
    assert_eq!(
        repair(&mut c, None),
        RepairOutcome::Unverifiable {
            reason: UnverifiableReason::NoEdc
        }
    );
}

#[test]
fn unprotected_and_non_data_sectors() {
    let msf = Msf::from_lba(50).unwrap();
    let mut z = build_sector(Mode::Mode0, msf, &[]).unwrap();
    z[2000] = 1;
    let damaged = z;
    assert_eq!(
        repair(&mut z, None),
        RepairOutcome::Unrepairable {
            reason: UnrepairableReason::NoEcc
        }
    );
    assert_eq!(z, damaged);
    // Audio: random samples, no sync.
    let mut audio = [0u8; SECTOR_SIZE];
    Rng::new(30).fill(&mut audio);
    let info = analyze(&audio);
    assert_eq!(info.mode, None);
    assert_eq!(info.evidence, ModeEvidence::None);
    assert_eq!(info.integrity, Integrity::Unprotected);
    assert_eq!(user_data(&audio).len(), SECTOR_SIZE);
    let copy = audio;
    assert_eq!(
        repair(&mut audio, None),
        RepairOutcome::Unverifiable {
            reason: UnverifiableReason::NotDataSector
        }
    );
    assert_eq!(audio, copy);
}

#[test]
fn damaged_headers_are_tolerated() {
    let mut rng = Rng::new(31);
    for i in 0..40 {
        // Mode 1: the header is in the EDC and ECC, so it comes back exactly.
        let orig = random_sector(&mut rng, Mode::Mode1, 20_000 + i);
        let mut s = orig;
        let mut pos = damage_header(&mut s, &mut rng);
        pos.extend(corrupt_random(&mut s, &mut rng, 3, 16..2352));
        pos.extend(corrupt_random(&mut s, &mut rng, 2, 0..12));
        pos.sort_unstable();
        pos.dedup();
        let out = repair(&mut s, None);
        assert!(out.is_good(), "{out:?}");
        assert_eq!(s, orig);
    }
    // Mode 1 whose mode byte reads 2: the ECC still identifies Mode 1.
    let orig = random_sector(&mut rng, Mode::Mode1, 30_000);
    let mut s = orig;
    s[MODE_BYTE] = 2;
    let info = analyze(&s);
    assert_eq!(
        (info.mode, info.evidence),
        (Some(Mode::Mode1), ModeEvidence::Ecc)
    );
    expect_repaired(&repair(&mut s, None), &[MODE_BYTE]);
    assert_eq!(s, orig);
    // Form 1 whose mode byte reads 1 and whose sync is gone: the EDC identifies it.
    let orig = random_sector(&mut rng, Mode::Mode2Form1, 30_001);
    let mut s = orig;
    s[MODE_BYTE] = 1;
    s[..12].fill(0x55);
    let info = analyze(&s);
    assert_eq!(
        (info.mode, info.evidence),
        (Some(Mode::Mode2Form1), ModeEvidence::Edc)
    );
    assert_eq!(info.sync, SyncStatus::Damaged(12));
    let out = repair(&mut s, None);
    assert!(out.is_good());
    assert_eq!(s, orig);
    // Form 1 with both subheader copies damaged plus data errors: the subheader is
    // inside EDC and ECC; detection falls back on the ECC.
    let mut s = orig;
    s[18] ^= 0x20; // first copy now claims Form 2
    s[21] ^= 0x01;
    corrupt_random(&mut s, &mut rng, 5, FORM1_USER);
    let info = analyze(&s);
    assert_eq!(
        (info.mode, info.evidence),
        (Some(Mode::Mode2Form1), ModeEvidence::Ecc)
    );
    assert_eq!(info.subheader_copies_match, Some(false));
    assert!(repair(&mut s, None).is_good());
    assert_eq!(s, orig);
    // Form 2 whose second submode copy was lost (this also breaks its EDC): with no
    // ECC support for Form 1, disagreeing copies mean Form 2.
    let orig = random_sector(&mut rng, Mode::Mode2Form2, 30_002);
    let mut s = orig;
    s[22] = 0;
    assert_eq!(analyze(&s).mode, Some(Mode::Mode2Form2));
}

#[test]
fn scrambled_sectors_must_be_descrambled_first() {
    let orig = random_sector(&mut Rng::new(32), Mode::Mode1, 40_000);
    let mut s = orig;
    scramble(&mut s);
    assert_ne!(analyze(&s).integrity, Integrity::Verified);
    descramble(&mut s);
    assert_eq!(s, orig);
    scramble(&mut s);
    scramble(&mut s);
    assert_eq!(s, orig);
}

#[test]
fn c2_with_drive_specific_layout() {
    let orig = random_sector(&mut Rng::new(33), Mode::Mode1, 41_000);
    let mut rng = Rng::new(34);
    let mut s = orig;
    let pos = corrupt_burst(&mut s, &mut rng, 1000, 160);
    let damaged = s;
    // A drive that sends LSB-first bits, two bytes early (bit k flags byte k + 2).
    let mut raw = [0u8; 294];
    for &p in &pos {
        let k = p - 2;
        raw[k / 8] |= 1 << (k % 8);
    }
    let c2 = C2Map::from_bytes_with(&raw, BitOrder::LsbFirst, 2).unwrap();
    assert_eq!(c2.iter_flagged().collect::<Vec<_>>(), pos);
    expect_repaired(&repair(&mut s, Some(&c2)), &pos);
    assert_eq!(s, orig);
    // Read with the wrong layout the flags are useless; still no false repair.
    let wrong = C2Map::from_mmc(&raw).unwrap();
    let mut s = damaged;
    let out = repair(&mut s, Some(&wrong));
    if out.is_good() {
        assert_eq!(s, orig);
    } else {
        assert_eq!(s, damaged);
    }
    // Misaligned flags on light damage: the flag-free retry still repairs it.
    let mut s = orig;
    let pos = corrupt_random(&mut s, &mut rng, 3, MODE1_USER);
    let off_by_one: Vec<usize> = pos.iter().map(|p| p + 1).collect();
    let c2 = c2_for(&off_by_one, &mut rng, 0);
    assert!(repair(&mut s, Some(&c2)).is_good());
    assert_eq!(s, orig);
}

/// The central guarantee: across many randomly damaged sectors, a sector reported
/// Clean or Repaired is exactly the original, and any other outcome leaves the
/// input untouched.
#[test]
fn randomized_damage_never_yields_a_false_repair() {
    const SECTORS: u64 = 4800;
    let mut repaired = [0u32; 8];
    let mut total = [0u32; 8];
    let mut false_repairs = 0u32;
    for seed in 0..SECTORS {
        let mut rng = Rng::new(0xC0DE_0000 + seed);
        let mode = if seed % 2 == 0 {
            Mode::Mode1
        } else {
            Mode::Mode2Form1
        };
        let lba = rng.below(300_000) as i32;
        let orig = random_sector(&mut rng, mode, lba);
        let lo = if mode == Mode::Mode1 { 0 } else { 16 };
        let regime = (seed / 2 % 8) as usize;
        let mut s = orig;
        let mut c2 = None;
        match regime {
            0 => {
                let k = 1 + rng.below(3);
                corrupt_random(&mut s, &mut rng, k, lo..SECTOR_SIZE);
            }
            1 => {
                let k = 4 + rng.below(37);
                corrupt_random(&mut s, &mut rng, k, lo..SECTOR_SIZE);
            }
            2 => {
                let k = 40 + rng.below(260);
                corrupt_random(&mut s, &mut rng, k, lo..SECTOR_SIZE);
            }
            3 => {
                let len = 1 + rng.below(200);
                let start = rng.in_range(16..SECTOR_SIZE - len);
                let pos = corrupt_burst(&mut s, &mut rng, start, len);
                let extra = rng.below(40);
                c2 = Some(c2_for(&pos, &mut rng, extra));
            }
            4 => {
                let len = 1 + rng.below(200);
                let start = rng.in_range(16..SECTOR_SIZE - len);
                corrupt_burst(&mut s, &mut rng, start, len);
            }
            5 => {
                let k = 10 + rng.below(250);
                let pos = corrupt_random(&mut s, &mut rng, k, lo..SECTOR_SIZE);
                let extra = rng.below(60);
                c2 = Some(c2_for(&pos, &mut rng, extra));
            }
            6 => {
                // Pointers that miss a fifth of the errors.
                let k = 10 + rng.below(150);
                let pos = corrupt_random(&mut s, &mut rng, k, lo..SECTOR_SIZE);
                let seen: Vec<usize> = pos.into_iter().filter(|_| rng.below(5) != 0).collect();
                c2 = Some(c2_for(&seen, &mut rng, 0));
            }
            _ => {
                if mode == Mode::Mode1 {
                    damage_header(&mut s, &mut rng);
                } else {
                    s[MODE_BYTE] ^= rng.nonzero_byte();
                }
                let k = rng.below(6);
                corrupt_random(&mut s, &mut rng, k, 16..SECTOR_SIZE);
            }
        }
        let damaged = s;
        if damaged == orig {
            continue;
        }
        total[regime] += 1;
        let out = repair(&mut s, c2.as_ref());
        match out {
            RepairOutcome::Repaired { .. } => {
                if s == orig {
                    repaired[regime] += 1;
                } else {
                    false_repairs += 1;
                }
            }
            RepairOutcome::Clean => false_repairs += 1,
            RepairOutcome::Unrepairable { .. } | RepairOutcome::Unverifiable { .. } => {
                assert_eq!(s, damaged, "seed {seed}: input changed without a repair");
            }
        }
    }
    assert_eq!(false_repairs, 0);
    // Light damage is always within reach; pointers carry the heavy cases.
    eprintln!("repaired per regime: {repaired:?} of {total:?}");
    assert_eq!(repaired[0], total[0]);
    assert_eq!(repaired[7], total[7]);
    assert!(repaired[1] * 20 >= total[1] * 19, "{repaired:?} {total:?}");
    assert!(repaired[3] * 20 >= total[3] * 19, "{repaired:?} {total:?}");
    assert!(repaired[5] * 2 >= total[5], "{repaired:?} {total:?}");
    assert!(
        repaired[2] < total[2],
        "heavy damage must exceed the code sometimes"
    );
}
