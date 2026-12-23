// SPDX-License-Identifier: GPL-3.0-or-later
//! Assembly tests over generated members: every level and rotation, whole,
//! with members missing, and with members' mapfile holes.

use std::sync::Arc;

use drivesalvage_discfs::{BadRanges, ByteRange};

use crate::array::Array;
use crate::geometry::{Geometry, Level, Parity, R10};
use crate::gf::{mul_xor_into, xor_into, GF};
use crate::source::{MemSource, Shared, Source};

/// Member images holding `data` laid out by `geo` (offsets honoured).
pub fn encode(geo: &Geometry, data: &[u8]) -> Vec<Vec<u8>> {
    let n = geo.slots();
    let mut m: Vec<Vec<u8>> = (0..n)
        .map(|s| vec![0u8; (geo.offsets[s] + geo.sizes[s]) as usize])
        .collect();
    let c = geo.chunk as usize;
    match geo.level {
        Level::Linear => {
            let mut base = 0usize;
            for s in 0..n {
                let len = geo.sizes[s] as usize;
                let o = geo.offsets[s] as usize;
                m[s][o..o + len].copy_from_slice(&data[base..base + len]);
                base += len;
            }
        }
        Level::Raid1 => {
            for s in 0..n {
                let o = geo.offsets[s] as usize;
                m[s][o..o + data.len()].copy_from_slice(data);
            }
        }
        Level::Raid10 { copies } => {
            for ch in 0..geo.r10_chunks(copies) {
                let src = &data[ch as usize * c..(ch as usize + 1) * c];
                for (s, r) in geo.r10_copies(copies, ch) {
                    let o = geo.offsets[s] as usize + r as usize * c;
                    m[s][o..o + c].copy_from_slice(src);
                }
            }
        }
        _ => {
            let d = geo.data_per_row();
            for r in 0..geo.rows() {
                let row = geo.row(r);
                let mut p = vec![0u8; c];
                let mut q = vec![0u8; c];
                let qe = row.q_exponents(n);
                for (k, &s) in row.data.iter().enumerate() {
                    let l = (r as usize * d + k) * c;
                    let src = &data[l..l + c];
                    let o = geo.offsets[s] as usize + r as usize * c;
                    m[s][o..o + c].copy_from_slice(src);
                    xor_into(&mut p, src);
                    mul_xor_into(&mut q, src, GF.pow2(qe[k]));
                }
                if let Some(s) = row.p {
                    let o = geo.offsets[s] as usize + r as usize * c;
                    m[s][o..o + c].copy_from_slice(&p);
                }
                if let Some(s) = row.q {
                    let o = geo.offsets[s] as usize + r as usize * c;
                    m[s][o..o + c].copy_from_slice(&q);
                }
            }
        }
    }
    m
}

pub fn pattern(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn levels() -> Vec<Level> {
    let mut v = vec![Level::Linear, Level::Raid0, Level::Raid1, Level::Raid4];
    for p in Parity::ALL {
        v.push(Level::Raid5 { parity: p });
        v.push(Level::Raid6 {
            parity: p,
            q_last: false,
        });
        v.push(Level::Raid6 {
            parity: p,
            q_last: true,
        });
    }
    for (near, far, offset) in [(2, 1, false), (3, 1, false), (1, 2, false), (1, 2, true)] {
        v.push(Level::Raid10 {
            copies: R10 { near, far, offset },
        });
    }
    v
}

fn tolerance(l: Level, n: usize) -> usize {
    match l {
        Level::Linear | Level::Raid0 => 0,
        Level::Raid1 => n - 1,
        Level::Raid10 { copies } => copies.copies() as usize - 1,
        l => l.parity_count(),
    }
}

fn read_all(a: &Array) -> Vec<u8> {
    let mut v = vec![0u8; a.size() as usize];
    // Odd-sized reads cross chunk boundaries.
    let mut o = 0;
    while o < v.len() {
        let n = (v.len() - o).min(3000);
        a.read_checked(o as u64, &mut v[o..o + n]);
        o += n;
    }
    v
}

#[test]
fn every_level_whole_and_degraded() {
    for level in levels() {
        for n in [4usize, 5] {
            if n < level.min_disks() + usize::from(level.parity_count() > 0) {
                continue;
            }
            let geo = Geometry {
                level,
                chunk: 1024,
                offsets: (0..n).map(|s| 512 * s as u64).collect(),
                sizes: vec![1024 * 12; n],
            };
            let size = geo.size() as usize;
            let data = pattern(size, 7 + n as u64);
            let members = encode(&geo, &data);
            let shared: Vec<Shared> = members
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    Arc::new(MemSource::new(
                        &format!("m{i}"),
                        m.clone(),
                        BadRanges::new(),
                    )) as Shared
                })
                .collect();
            let all: Vec<Option<Shared>> = shared.iter().cloned().map(Some).collect();
            let a = Array::new(geo.clone(), all, "t").unwrap();
            assert_eq!(read_all(&a), data, "{level:?} n={n} whole");
            assert!(a.bad().ranges().is_empty());
            let t = tolerance(level, n);
            // Every set of up to `t` missing members reads back whole.
            for miss in 0..n {
                for miss2 in miss..n {
                    let lost: Vec<usize> = if miss == miss2 {
                        vec![miss]
                    } else {
                        vec![miss, miss2]
                    };
                    let mut ms: Vec<Option<Shared>> = shared.iter().cloned().map(Some).collect();
                    for &l in &lost {
                        ms[l] = None;
                    }
                    let a = Array::new(geo.clone(), ms, "t").unwrap();
                    let got = read_all(&a);
                    // RAID-10: two lost members may hold both copies of a chunk.
                    let both_copies_lost = match level {
                        Level::Raid10 { copies } => (0..geo.r10_chunks(copies)).any(|ch| {
                            geo.r10_copies(copies, ch)
                                .iter()
                                .all(|(s, _)| lost.contains(s))
                        }),
                        _ => false,
                    };
                    let whole = match level {
                        Level::Raid10 { .. } => !both_copies_lost,
                        _ => lost.len() <= t,
                    };
                    if whole {
                        assert_eq!(got, data, "{level:?} n={n} lost {lost:?}");
                        assert!(a.bad().ranges().is_empty(), "{level:?} lost {lost:?}");
                    } else {
                        // Exactly the bytes listed bad differ (or are zero).
                        assert!(
                            !a.bad().ranges().is_empty(),
                            "{level:?} n={n} lost {lost:?}"
                        );
                        for (i, (g, d)) in got.iter().zip(&data).enumerate() {
                            if g != d {
                                assert!(
                                    a.bad().overlaps(i as u64, i as u64 + 1),
                                    "{level:?} n={n} lost {lost:?}: byte {i} wrong but not listed bad"
                                );
                            }
                        }
                        for r in a.bad().ranges() {
                            assert!(
                                got[r.start as usize..r.end as usize]
                                    .iter()
                                    .all(|&b| b == 0),
                                "{level:?} lost {lost:?}: bad bytes not zero"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn mapfile_holes_are_rebuilt_from_parity() {
    let geo = Geometry {
        level: Level::Raid6 {
            parity: Parity::LeftSymmetric,
            q_last: false,
        },
        chunk: 4096,
        offsets: vec![0; 5],
        sizes: vec![4096 * 16; 5],
    };
    let data = pattern(geo.size() as usize, 99);
    let members = encode(&geo, &data);
    // Members 1 and 3 each lose a stretch; member 4 loses a third stretch
    // that overlaps both: the overlap of all three cannot be rebuilt.
    let holes = [
        (1usize, ByteRange::new(5000, 30000)),
        (3, ByteRange::new(20000, 40000)),
        (4, ByteRange::new(25000, 26000)),
    ];
    let ms: Vec<Option<Shared>> = members
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let mut img = m.clone();
            let mut bad = Vec::new();
            for (s, r) in holes {
                if s == i {
                    img[r.start as usize..r.end as usize].fill(0xEE);
                    bad.push(r);
                }
            }
            Some(Arc::new(MemSource::new("m", img, BadRanges::from_ranges(bad))) as Shared)
        })
        .collect();
    let a = Array::new(geo.clone(), ms, "t").unwrap();
    let got = read_all(&a);
    let mut wrong = 0;
    for (i, (g, d)) in got.iter().zip(&data).enumerate() {
        if g != d {
            wrong += 1;
            assert!(a.bad().overlaps(i as u64, i as u64 + 1));
        }
    }
    // Only data bytes in 25000..26000 of members 1, 3 or 4 are lost.
    assert!(wrong > 0 && wrong <= 3 * 1000, "{wrong}");
    assert!(a.bad().total_below(a.size()) <= 3 * 1000);
}

#[test]
fn spec_assembly_and_volume_reader() {
    use std::io::{Read, Seek, SeekFrom};
    let geo = Geometry {
        level: Level::Raid5 {
            parity: Parity::LeftAsymmetric,
        },
        chunk: 8192,
        offsets: vec![4096; 3],
        sizes: vec![8192 * 4; 3],
    };
    let data = pattern(geo.size() as usize, 3);
    let members = encode(&geo, &data);
    // Given in another order on the command line: 2, 0, 1.
    let inputs: Vec<Shared> = [2usize, 0, 1]
        .iter()
        .map(|&i| Arc::new(MemSource::new("m", members[i].clone(), BadRanges::new())) as Shared)
        .collect();
    let spec =
        crate::geometry::LayoutSpec::parse("raid5:la:chunk=8k:offset=4k:order=1,-,0").unwrap();
    let a = crate::scan::assemble_spec(&inputs, &spec).unwrap();
    assert_eq!(a.size(), data.len() as u64);
    let mut r = crate::source::Reader::new(Arc::new(a));
    let mut v = Vec::new();
    r.read_to_end(&mut v).unwrap();
    assert_eq!(v, data);
    r.seek(SeekFrom::Start(10_000)).unwrap();
    let mut b = [0u8; 100];
    r.read_exact(&mut b).unwrap();
    assert_eq!(&b[..], &data[10_000..10_100]);
}

#[test]
fn md_superblocks_assemble() {
    let geo = Geometry {
        level: Level::Raid5 {
            parity: Parity::LeftSymmetric,
        },
        chunk: 65536,
        offsets: vec![1 << 20; 4],
        sizes: vec![65536 * 8; 4],
    };
    let data = pattern(geo.size() as usize, 5);
    let mut members = encode(&geo, &data);
    for (i, m) in members.iter_mut().enumerate() {
        let sb = crate::md::tests::sb1([9; 16], 5, 2, 128, 4, i as u32, 2048, 1024, 10, 8);
        m[4096..8192].copy_from_slice(&sb);
    }
    // Member 2 is stale (fewer events): it is left out and rebuilt.
    let sb = crate::md::tests::sb1([9; 16], 5, 2, 128, 4, 2, 2048, 1024, 7, 8);
    members[2][4096..8192].copy_from_slice(&sb);
    members[2][(1 << 20)..(1 << 20) + 65536 * 8].fill(0x55);
    let inputs: Vec<(String, Shared)> = members
        .iter()
        .enumerate()
        .map(|(i, m)| {
            (
                format!("m{i}"),
                Arc::new(MemSource::new(
                    &format!("m{i}"),
                    m.clone(),
                    BadRanges::new(),
                )) as Shared,
            )
        })
        .collect();
    let sc = crate::scan::scan(&inputs, crate::scan::ScanOptions::default());
    assert_eq!(sc.md.len(), 1);
    let (set, a) = &sc.md[0];
    assert_eq!(set.stale.len(), 1);
    let a = a.as_ref().unwrap();
    assert_eq!(a.state().missing, vec![2]);
    let got = read_all(a);
    assert_eq!(got, data);
}
