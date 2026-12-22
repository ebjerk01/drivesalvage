// SPDX-License-Identifier: GPL-3.0-or-later
//! Sample store tests: round trip, torn writes, mid-file damage, combining stores.
//!
//! Provenance: our own tests.

mod common;

use std::fs::{self, OpenOptions};
use std::io::Write;

use common::*;
use drivesalvage_merge::store::HEADER_LEN;
use drivesalvage_merge::{
    merge_range, MemSamples, MergeConfig, Merger, ReadSample, RunOptions, SampleSource,
    SampleStore, SourceId, StoreError, StoreSet,
};

fn some_samples(n: usize, ss: usize) -> Vec<ReadSample> {
    let mut rng = Rng::new(5);
    (0..n)
        .map(|i| {
            let src = SourceId::new(format!("drive-{}", i % 2), 176 * (i as u32 % 4), "m");
            let lba = (i / 3) as i64 - 2;
            if i % 5 == 4 {
                ReadSample::failed(
                    lba,
                    1 + i as u32 / 7,
                    src,
                    (i % 2 == 0).then_some((3, 0x11, 5)),
                )
            } else {
                let bytes: Vec<u8> = (0..ss).map(|_| rng.byte()).collect();
                let c2 = (i % 3 != 0).then(|| (0..ss.div_ceil(8)).map(|_| rng.byte()).collect());
                ReadSample::data(lba, 1 + i as u32 / 7, src, bytes, c2)
            }
        })
        .collect()
}

fn by_lba(samples: &[ReadSample], lba: i64) -> Vec<ReadSample> {
    samples.iter().filter(|s| s.lba == lba).cloned().collect()
}

#[test]
fn round_trip() {
    let dir = TempDir::new("rt");
    let path = dir.join("s.dsm");
    let samples = some_samples(30, 64);
    {
        let mut st = SampleStore::create(&path, 64).unwrap();
        assert!(st.is_empty());
        st.append(&samples[0]).unwrap();
        st.append_batch(&samples[1..]).unwrap();
        st.sync().unwrap();
        assert_eq!(st.len(), 30);
        // Readable before closing.
        assert_eq!(st.samples(-2).unwrap(), by_lba(&samples, -2));
    }
    let (mut st, rep) = SampleStore::open_read_only(&path).unwrap();
    assert_eq!(rep.records, 30);
    assert_eq!(rep.torn_tail_bytes, 0);
    assert!(rep.skipped.is_empty());
    assert_eq!(st.sector_size(), 64);
    assert_eq!(st.len(), 30);
    assert_eq!(st.lbas(), (-2..8).collect::<Vec<i64>>());
    for lba in st.lbas() {
        assert_eq!(st.samples(lba).unwrap(), by_lba(&samples, lba));
        assert_eq!(st.sample_count(lba), 3);
    }
    assert_eq!(
        st.passes().into_iter().collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5]
    );
    assert_eq!(st.next_pass(), 6);
    let mut all = Vec::new();
    st.for_each_sample(|s| {
        all.push(s);
        Ok(())
    })
    .unwrap();
    assert_eq!(all, samples);
    assert!(matches!(st.append(&samples[0]), Err(StoreError::ReadOnly)));
}

#[test]
fn rejects_bad_samples_and_files() {
    let dir = TempDir::new("bad");
    let path = dir.join("s.dsm");
    let mut st = SampleStore::create(&path, 64).unwrap();
    let wrong = ReadSample::data(0, 1, SourceId::new("d", 0, "m"), vec![0; 63], None);
    assert!(matches!(
        st.append(&wrong),
        Err(StoreError::InvalidSample(_))
    ));
    assert_eq!(st.len(), 0);
    drop(st);
    assert!(
        SampleStore::create(&path, 64).is_err(),
        "create must not clobber"
    );
    assert!(matches!(
        SampleStore::open_or_create(&path, 2048),
        Err(StoreError::SectorSizeMismatch { .. })
    ));
    let other = dir.join("not-a-store");
    fs::write(&other, b"hello, this is not a sample store at all").unwrap();
    assert!(matches!(
        SampleStore::open(&other),
        Err(StoreError::BadHeader(_))
    ));
    assert!(SampleStore::create(&dir.join("z"), 0).is_err());
}

#[test]
fn torn_tail_is_truncated_and_appending_resumes() {
    let dir = TempDir::new("torn");
    let path = dir.join("s.dsm");
    let samples = some_samples(12, 2352);
    {
        let mut st = SampleStore::create(&path, 2352).unwrap();
        st.append_batch(&samples[..10]).unwrap();
        st.sync().unwrap();
    }
    let full = fs::metadata(&path).unwrap().len();
    // A crash in the middle of writing the 10th record.
    let f = OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(full - 20).unwrap();
    drop(f);

    // Read-only open reports the torn tail but leaves the file alone.
    let (st, rep) = SampleStore::open_read_only(&path).unwrap();
    assert_eq!(rep.records, 9);
    assert!(rep.torn_tail_bytes > 0);
    assert!(!rep.truncated);
    assert_eq!(fs::metadata(&path).unwrap().len(), full - 20);
    drop(st);

    let (mut st, rep) = SampleStore::open(&path).unwrap();
    assert_eq!(rep.records, 9);
    assert!(rep.truncated);
    assert_eq!(
        fs::metadata(&path).unwrap().len(),
        full - 20 - rep.torn_tail_bytes
    );
    st.append_batch(&samples[9..12]).unwrap();
    st.sync().unwrap();
    drop(st);

    // Garbage after the last record (e.g. a partially written batch) is a torn
    // tail too.
    let mut f = OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(b"SMPL\x10\x00\x00\x00partial").unwrap();
    drop(f);

    let (mut st, rep) = SampleStore::open(&path).unwrap();
    assert_eq!(rep.records, 12);
    assert_eq!(rep.torn_tail_bytes, 15);
    let mut all = Vec::new();
    st.for_each_sample(|s| {
        all.push(s);
        Ok(())
    })
    .unwrap();
    assert_eq!(all, samples);
}

#[test]
fn damaged_record_in_the_middle_is_skipped() {
    let dir = TempDir::new("mid");
    let path = dir.join("s.dsm");
    let samples = some_samples(10, 512);
    let mut st = SampleStore::create(&path, 512).unwrap();
    let mut offsets = vec![];
    for s in &samples {
        offsets.push(fs::metadata(&path).unwrap().len());
        st.append(s).unwrap();
    }
    st.sync().unwrap();
    drop(st);
    let len = fs::metadata(&path).unwrap().len();
    assert_eq!(offsets[0], HEADER_LEN);

    // Flip a byte inside record 3 (bit rot).
    let mut bytes = fs::read(&path).unwrap();
    bytes[offsets[3] as usize + 100] ^= 0xFF;
    fs::write(&path, &bytes).unwrap();

    let (mut st, rep) = SampleStore::open(&path).unwrap();
    assert_eq!(rep.records, 9);
    assert_eq!(rep.skipped, vec![(offsets[3], offsets[4] - offsets[3])]);
    assert_eq!(rep.torn_tail_bytes, 0);
    assert_eq!(
        fs::metadata(&path).unwrap().len(),
        len,
        "mid-file damage is not truncated"
    );
    let mut all = Vec::new();
    st.for_each_sample(|s| {
        all.push(s);
        Ok(())
    })
    .unwrap();
    let mut want = samples.clone();
    want.remove(3);
    assert_eq!(all, want);
    // Appending still works after a skipped region.
    st.append(&samples[3]).unwrap();
    drop(st);
    let (st, rep) = SampleStore::open_read_only(&path).unwrap();
    assert_eq!(rep.records, 10);
    assert_eq!(st.len(), 10);
}

#[test]
fn header_damage_is_fatal() {
    let dir = TempDir::new("hdr");
    let path = dir.join("s.dsm");
    SampleStore::create(&path, 2048).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[13] ^= 1;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        SampleStore::open_read_only(&path),
        Err(StoreError::BadHeader(_))
    ));
}

/// Two drives, two stores, merged as a set and by import: the same result, and
/// better than either drive alone.
#[test]
fn stores_from_two_drives_merge() {
    let dir = TempDir::new("two");
    let n = 24;
    let disc = Disc::new(91, 0, n, |i, rng| {
        (i % 4 != 0).then(|| heavy(rng, 300, 0.3))
    });
    let mut rng = Rng::new(92);
    let model = ReadModel::default();
    let mut paths = vec![];
    for name in ["A", "B"] {
        let mut mem = MemSamples::new(SS);
        disc.read_passes(&mut mem, 1, 3, &drive(name), &model, &mut rng);
        let path = dir.join(&format!("{name}.dsm"));
        let mut st = SampleStore::create(&path, SS).unwrap();
        for lba in mem.lbas() {
            st.append_batch(&mem.samples_at(lba).unwrap()).unwrap();
        }
        st.sync().unwrap();
        paths.push(path);
    }
    let cfg = MergeConfig {
        search_budget: 256,
        ..MergeConfig::default()
    };
    let merger = Merger::new(SS, MockCheck::new(), cfg);
    let opts = RunOptions::default();
    let mut single = vec![];
    for p in &paths {
        let (mut st, _) = SampleStore::open_read_only(p).unwrap();
        single.push(merge_range(&mut st, &merger, &opts, &mut []).unwrap());
    }
    let stores = paths
        .iter()
        .map(|p| SampleStore::open_read_only(p).unwrap().0)
        .collect();
    let mut set = StoreSet::new(stores).unwrap();
    let both = merge_range(&mut set, &merger, &opts, &mut []).unwrap();

    let combined = dir.join("combined.dsm");
    let mut c = SampleStore::create(&combined, SS).unwrap();
    for p in &paths {
        let (mut st, _) = SampleStore::open_read_only(p).unwrap();
        assert_eq!(c.import_from(&mut st).unwrap(), st.len());
    }
    let imported = merge_range(&mut c, &merger, &opts, &mut []).unwrap();

    let (a, b) = (single[0].summary.recovered(), single[1].summary.recovered());
    let ab = both.summary.recovered();
    eprintln!("A {a}, B {b}, A+B {ab}");
    assert_eq!(imported.sectors, both.sectors);
    assert!(ab > a.max(b), "A {a} B {b} A+B {ab}");
    assert_eq!(both.summary.sources.len(), 2);

    // Mismatched sector sizes are refused.
    let odd = SampleStore::create(&dir.join("odd.dsm"), 2048).unwrap();
    let (st, _) = SampleStore::open_read_only(&paths[0]).unwrap();
    assert!(StoreSet::new(vec![st, odd]).is_err());
}
