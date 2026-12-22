// SPDX-License-Identifier: GPL-3.0-or-later
//! NTFS against ntfs-3g/ntfsprogs as black-box oracles: a volume made by
//! `mkntfs` and filled through an `ntfs-3g` FUSE mount of our own image file
//! (many files, Unicode names, a deep tree, fragmented, sparse and
//! compressed files, alternate data streams, hard links, attribute lists,
//! Interix symlinks, deleted files), then read with our reader: every file
//! must extract byte-identically, deleted files must match what
//! `ntfsundelete` lists, and damaged copies (boot sector, $MFT record,
//! MFT ranges, data clusters, random corruption) must degrade as documented.
//!
//! Ignored by default (needs ntfs-3g, mkntfs, ntfsundelete and FUSE):
//! `cargo test -p drivesalvage-diskfs --test ntfs_oracle -- --ignored`.
//! Tested with ntfs-3g 2022.10.3 (Ubuntu 1:2022.10.3-5ubuntu1.1).

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use drivesalvage_discfs::{
    extract_entries, BadRanges, ByteRange, DiscImage, EntryKind, ExtractOptions, Recovery, Status,
};
use drivesalvage_diskfs::{analyze_volume, ntfs, probe_volume, FsKind, FsOptions, FsReport};
use drivesalvage_image::mapfile::Mapfile;

/// A scratch directory that is unmounted and removed on drop.
struct Scratch {
    dir: PathBuf,
    mounted: Option<(PathBuf, Child)>,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ds-ntfs-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch { dir, mounted: None }
    }

    fn mount(&mut self, img: &Path) -> PathBuf {
        let m = self.dir.join("mnt");
        fs::create_dir_all(&m).unwrap();
        let child = Command::new("ntfs-3g")
            .arg("-o")
            .arg("streams_interface=windows,no_detach")
            .arg(img)
            .arg(&m)
            .stdout(Stdio::null())
            .spawn()
            .expect("ntfs-3g");
        self.mounted = Some((m.clone(), child));
        let t = Instant::now();
        loop {
            let mounts = fs::read_to_string("/proc/mounts").unwrap();
            if mounts.contains(m.to_str().unwrap()) {
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "ntfs-3g did not mount"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        m
    }

    fn unmount(&mut self) {
        if let Some((m, mut child)) = self.mounted.take() {
            let ok = Command::new("fusermount3")
                .arg("-u")
                .arg(&m)
                .status()
                .is_ok_and(|s| s.success())
                || Command::new("fusermount")
                    .arg("-u")
                    .arg(&m)
                    .status()
                    .is_ok_and(|s| s.success());
            assert!(ok, "fusermount -u failed");
            child.wait().unwrap();
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.mounted.is_some() {
            self.unmount();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn tool(name: &str) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {name}"))
        .output()
        .is_ok_and(|o| o.status.success())
}

fn tools_present() -> bool {
    let ok = [
        "mkntfs",
        "ntfs-3g",
        "ntfsundelete",
        "ntfscluster",
        "setfattr",
    ]
    .iter()
    .all(|t| tool(t))
        && (tool("fusermount3") || tool("fusermount"))
        && Path::new("/dev/fuse").exists();
    if !ok {
        eprintln!(
            "skipped: needs mkntfs, ntfs-3g, ntfsundelete, setfattr, fusermount and /dev/fuse"
        );
    }
    ok
}

/// Deterministic bytes.
fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Compressible text.
fn text(seed: u64, n: usize) -> Vec<u8> {
    let words = [
        "family ", "photos ", "summer ", "holiday ", "2024 ", "beach ", "\n",
    ];
    let r = noise(seed, n);
    let mut out = Vec::with_capacity(n);
    let mut i = 0;
    while out.len() < n {
        out.extend_from_slice(words[r[i % n] as usize % words.len()].as_bytes());
        i += 1;
    }
    out.truncate(n);
    out
}

struct Volume {
    _s: Scratch,
    img: PathBuf,
    /// Path in the volume -> content.
    files: BTreeMap<String, Vec<u8>>,
    /// Deleted files -> content.
    gone: BTreeMap<String, Vec<u8>>,
    dirs: Vec<String>,
    symlinks: Vec<String>,
}

fn put(m: &Path, files: &mut BTreeMap<String, Vec<u8>>, p: &str, data: Vec<u8>) {
    let f = m.join(p.trim_start_matches('/'));
    fs::create_dir_all(f.parent().unwrap()).unwrap();
    fs::write(&f, &data).unwrap();
    files.insert(p.to_string(), data);
}

fn setattr(p: &Path, v: &str) {
    let ok = Command::new("setfattr")
        .args(["-h", "-v", v, "-n", "system.ntfs_attrib_be"])
        .arg(p)
        .status()
        .unwrap()
        .success();
    assert!(ok, "setfattr {}", p.display());
}

/// Make and fill the volume.
fn build(tag: &str, cluster: u32) -> Volume {
    let mut s = Scratch::new(tag);
    let img = s.dir.join("v.img");
    fs::File::create(&img).unwrap().set_len(96 << 20).unwrap();
    let ok = Command::new("mkntfs")
        .args(["-F", "-q", "-L", "Familie", "-c", &cluster.to_string()])
        .arg(&img)
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "mkntfs");
    let m = s.mount(&img);
    let mut files = BTreeMap::new();
    let mut gone = BTreeMap::new();
    let mut dirs = Vec::new();
    // Many files of all sizes (resident and not).
    for i in 0..400u64 {
        let n = (noise(i, 4)[0] as usize * 97 + i as usize * 31) % 30_000;
        put(
            &m,
            &mut files,
            &format!("/many/IMG_{i:04}.JPG"),
            noise(1000 + i, n),
        );
    }
    dirs.push("/many".into());
    // Unicode names.
    for (i, p) in [
        "/Bilder – sommer 2024/Æblegrød på Ærø.jpg",
        "/Bilder – sommer 2024/日本語のファイル.txt",
        "/Bilder – sommer 2024/emoji 😀 file.bin",
        "/Ελληνικά/ψ.dat",
    ]
    .iter()
    .enumerate()
    {
        put(&m, &mut files, p, noise(50 + i as u64, 5000 + i * 1000));
    }
    dirs.extend(["/Bilder – sommer 2024".to_string(), "/Ελληνικά".to_string()]);
    // A deep tree.
    let mut deep = String::new();
    for d in 0..30 {
        deep.push_str(&format!("/level{d}"));
        dirs.push(deep.clone());
    }
    put(
        &m,
        &mut files,
        &format!("{deep}/leaf.txt"),
        b"deep leaf\n".to_vec(),
    );
    // A fragmented file: appends interleaved with filler files, which are
    // then deleted.
    let frag = m.join("fragmented.bin");
    let mut fdata = Vec::new();
    for r in 0..40u64 {
        let chunk = noise(7000 + r, 3 * cluster as usize + 100);
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&frag)
            .unwrap();
        std::io::Write::write_all(&mut f, &chunk).unwrap();
        drop(f);
        fdata.extend_from_slice(&chunk);
        fs::write(
            m.join(format!("filler{r}")),
            noise(8000 + r, 2 * cluster as usize),
        )
        .unwrap();
    }
    for r in 0..40 {
        fs::remove_file(m.join(format!("filler{r}"))).unwrap();
    }
    files.insert("/fragmented.bin".into(), fdata);
    // A sparse file.
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::File::create(m.join("sparse.vhd")).unwrap();
        let mut want = vec![0u8; 9 << 20];
        for (off, seed) in [(0usize, 1u64), (5 << 20, 2), ((9 << 20) - 1000, 3)] {
            let d = noise(seed + 9000, 1000);
            f.seek(SeekFrom::Start(off as u64)).unwrap();
            f.write_all(&d).unwrap();
            want[off..off + 1000].copy_from_slice(&d);
        }
        files.insert("/sparse.vhd".into(), want);
    }
    // Compressed files (folder with the compressed attribute set first).
    let cdir = m.join("Compressed");
    fs::create_dir(&cdir).unwrap();
    setattr(&cdir, "0x00000800");
    dirs.push("/Compressed".into());
    put(&m, &mut files, "/Compressed/letter.txt", text(1, 300_000));
    put(&m, &mut files, "/Compressed/random.bin", noise(77, 150_000));
    let mut mixed = text(2, 70_000);
    mixed.extend(vec![0u8; 200_000]);
    mixed.extend(noise(78, 70_001));
    mixed.extend(text(3, 12_345));
    put(&m, &mut files, "/Compressed/mixed.dat", mixed);
    put(&m, &mut files, "/Compressed/tiny.txt", b"tiny\n".to_vec());
    // Alternate data streams.
    put(&m, &mut files, "/streams.txt", b"main stream\n".to_vec());
    put(
        &m,
        &mut files,
        "/streams.txt:Zone.Identifier",
        b"[ZoneTransfer]\r\nZoneId=3\r\n".to_vec(),
    );
    put(&m, &mut files, "/streams.txt:big", noise(99, 60_000));
    // Hard links.
    put(&m, &mut files, "/links/original.doc", noise(123, 12_000));
    fs::create_dir_all(m.join("links/other")).unwrap();
    fs::hard_link(
        m.join("links/original.doc"),
        m.join("links/other/second.doc"),
    )
    .unwrap();
    fs::hard_link(m.join("links/original.doc"), m.join("third.doc")).unwrap();
    files.insert(
        "/links/other/second.doc".into(),
        files["/links/original.doc"].clone(),
    );
    files.insert("/third.doc".into(), files["/links/original.doc"].clone());
    dirs.extend(["/links".to_string(), "/links/other".to_string()]);
    // Attribute lists: a file with so many named streams and links that its
    // attributes spill into extension records.
    put(&m, &mut files, "/crowded.bin", noise(321, 40_000));
    for k in 0..40 {
        put(
            &m,
            &mut files,
            &format!("/crowded.bin:stream{k:02}"),
            noise(400 + k, 300),
        );
    }
    for k in 0..12 {
        let p = format!("/crowd-link-with-a-rather-long-name-number-{k:02}.bin");
        fs::hard_link(m.join("crowded.bin"), m.join(&p[1..])).unwrap();
        files.insert(p.clone(), files["/crowded.bin"].clone());
        for s in 0..40 {
            let sv = files[&format!("/crowded.bin:stream{s:02}")].clone();
            files.insert(format!("{p}:stream{s:02}"), sv);
        }
    }
    // A symbolic link and an empty file.
    std::os::unix::fs::symlink("many/IMG_0001.JPG", m.join("shortcut")).unwrap();
    put(&m, &mut files, "/empty.txt", Vec::new());
    // Deleted files, and a deleted folder with its contents.
    for (p, d) in [
        ("/deleted-small.txt", b"small deleted file\n".to_vec()),
        ("/deleted-photo.jpg", noise(555, 123_456)),
        ("/Trash/inner1.bin", noise(556, 40_000)),
        ("/Trash/inner2.txt", b"inner two\n".to_vec()),
    ] {
        let f = m.join(&p[1..]);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, &d).unwrap();
        gone.insert(p.to_string(), d);
    }
    for p in [
        "deleted-small.txt",
        "deleted-photo.jpg",
        "Trash/inner1.bin",
        "Trash/inner2.txt",
    ] {
        fs::remove_file(m.join(p)).unwrap();
    }
    fs::remove_dir(m.join("Trash")).unwrap();
    s.unmount();
    Volume {
        _s: s,
        img,
        files,
        gone,
        dirs,
        symlinks: vec!["/shortcut".into()],
    }
}

fn open(data: &[u8], bad: BadRanges) -> DiscImage<Cursor<Vec<u8>>> {
    DiscImage::new(Cursor::new(data.to_vec()), 0, bad).unwrap()
}

fn read(data: &[u8], bad: BadRanges, deleted: bool) -> FsReport {
    let mut img = open(data, bad);
    assert_eq!(probe_volume(&mut img), Some(FsKind::Ntfs));
    analyze_volume(&mut img, FsOptions { deleted }).unwrap()
}

/// Extract `entries` and return path -> bytes of the files written.
fn extract(
    data: &[u8],
    bad: BadRanges,
    entries: &[drivesalvage_discfs::Entry],
    tag: &str,
) -> BTreeMap<String, Vec<u8>> {
    let s = Scratch::new(tag);
    let out = s.dir.join("out");
    let mut img = open(data, bad);
    let opts = ExtractOptions {
        include_damaged: true,
        ..ExtractOptions::default()
    };
    let r = extract_entries(&mut img, entries, &out, opts, None).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    r.written
        .iter()
        .map(|w| (w.path.clone(), fs::read(&w.output).unwrap()))
        .collect()
}

fn check_full(v: &Volume, r: &FsReport, fragmented: bool) {
    assert_eq!(r.label.as_deref(), Some("Familie"));
    assert_eq!(
        r.details.get("ntfs_version").map(String::as_str),
        Some("3.1")
    );
    let by_path: BTreeMap<&str, &drivesalvage_discfs::Entry> =
        r.entries.iter().map(|e| (e.path.as_str(), e)).collect();
    for p in v.files.keys() {
        let e = by_path
            .get(p.as_str())
            .unwrap_or_else(|| panic!("{p} not listed"));
        assert_eq!(e.kind, EntryKind::File, "{p}");
        assert_eq!(e.status, Status::Intact, "{p}");
    }
    for d in &v.dirs {
        assert_eq!(
            by_path.get(d.as_str()).map(|e| e.kind),
            Some(EntryKind::Directory),
            "{d}"
        );
    }
    for l in &v.symlinks {
        assert_eq!(
            by_path.get(l.as_str()).map(|e| e.kind),
            Some(EntryKind::Symlink),
            "{l}"
        );
    }
    let files = r
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .count();
    assert_eq!(files, v.files.len(), "no extra files");
    assert!(
        !r.entries.iter().any(|e| e.path.starts_with("/$")),
        "metafiles are not listed"
    );
    let ext: u64 = r.details["extension_records"].parse().unwrap();
    assert!(ext > 0, "the crowded file needs extension records");
    let crowded = by_path["/crowded.bin"];
    assert!(crowded.notes.iter().any(|n| n.contains("hard link")));
    let frag = by_path["/fragmented.bin"];
    assert!(
        !fragmented || frag.extents.len() > 10,
        "fragmented: {} extents",
        frag.extents.len()
    );
}

#[test]
#[ignore]
fn ntfs3g_volume_lists_and_extracts_exactly() {
    if !tools_present() {
        return;
    }
    for cluster in [4096u32, 512, 65536] {
        let v = build(&format!("full{cluster}"), cluster);
        let data = fs::read(&v.img).unwrap();
        let r = read(&data, BadRanges::new(), true);
        assert!(
            r.issues
                .iter()
                .all(|i| i.severity == drivesalvage_discfs::Severity::Info),
            "{:#?}",
            r.issues
        );
        check_full(&v, &r, cluster == 4096);
        let got = extract(&data, BadRanges::new(), &r.entries, &format!("x{cluster}"));
        assert_eq!(got.len(), v.files.len());
        for (p, want) in &v.files {
            assert!(got[p] == *want, "{p} differs (cluster {cluster})");
        }
        // Deleted files: listed with their old paths, and the ones rated
        // Good come back byte-identical.
        for (p, want) in &v.gone {
            let e = r.deleted.iter().find(|e| e.path == *p).unwrap_or_else(|| {
                panic!(
                    "deleted {p} not listed: {:#?}",
                    r.deleted.iter().map(|e| &e.path).collect::<Vec<_>>()
                )
            });
            assert!(e.deleted);
            assert_eq!(e.size, Some(want.len() as u64));
            assert_eq!(e.recovery, Some(Recovery::Good), "{p}");
        }
        assert!(r
            .deleted
            .iter()
            .any(|e| e.path == "/Trash" && e.kind == EntryKind::Directory));
        let files: Vec<_> = r
            .deleted
            .iter()
            .filter(|e| v.gone.contains_key(&e.path))
            .cloned()
            .collect();
        let got = extract(&data, BadRanges::new(), &files, &format!("d{cluster}"));
        for (p, want) in &v.gone {
            assert!(got[p] == *want, "deleted {p} differs");
        }
        // ntfsundelete agrees on every deleted file it can recover.
        let o = Command::new("ntfsundelete").arg(&v.img).output().unwrap();
        let text = String::from_utf8_lossy(&o.stdout);
        let mut theirs = 0;
        for line in text.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 7 || f[0].parse::<u64>().is_err() || f[2] != "100%" {
                continue;
            }
            let name = f[6..].join(" ");
            let size: u64 = f[5].parse().unwrap();
            if name.starts_with("filler") {
                continue; // fillers of the fragmented file, reused or not
            }
            theirs += 1;
            assert!(
                r.deleted
                    .iter()
                    .any(|e| e.path.ends_with(&format!("/{name}")) && e.size == Some(size)),
                "ntfsundelete lists {name} ({size} bytes), we do not"
            );
        }
        assert_eq!(theirs, v.gone.len(), "{text}");
    }
}

#[test]
#[ignore]
fn ntfs3g_volume_damage() {
    if !tools_present() {
        return;
    }
    let v = build("damage", 4096);
    let data = fs::read(&v.img).unwrap();
    let r = read(&data, BadRanges::new(), true);
    let cl: u64 = r.details["cluster_size"].parse().unwrap();
    let rs: u64 = r.details["mft_record_size"].parse().unwrap();
    let mft = r.details["mft_cluster"].parse::<u64>().unwrap() * cl;
    let mirr = r.details["mftmirr_cluster"].parse::<u64>().unwrap() * cl;

    // 1. Boot sector unrescued (and zeroed): the backup boot sector is used,
    //    through a real ddrescue mapfile.
    let mut z = data.clone();
    z[..512].fill(0);
    let map = Mapfile::parse(&format!(
        "0x0 + 1\n0x0 0x200 -\n0x200 {:#x} +\n",
        data.len() - 512
    ))
    .unwrap();
    let bad = BadRanges::from_mapfile(&map, 0);
    let mut img = open(&z, bad.clone());
    assert!(ntfs::probe(&mut img));
    let r1 = read(&z, bad, false);
    assert!(r1.details["boot_sector"].starts_with("backup"));
    check_full(&v, &r1, true);

    // 2. $MFT's own record unrescued: $MFTMirr is used.
    let bad = BadRanges::from_ranges([ByteRange::new(mft, mft + rs)]);
    let r2 = read(&data, bad, false);
    assert!(
        r2.issues.iter().any(|i| i.message.contains("$MFTMirr")),
        "{:#?}",
        r2.issues
    );
    check_full(&v, &r2, true);

    // 3. $MFT record and its mirror both unrescued: the MFT is rebuilt by
    //    scanning; every file is still found.
    let bad = BadRanges::from_ranges([
        ByteRange::new(mft, mft + rs),
        ByteRange::new(mirr, mirr + rs),
    ]);
    let r3 = read(&data, bad.clone(), false);
    assert!(
        r3.issues.iter().any(|i| i.message.contains("scanning")),
        "{:#?}",
        r3.issues
    );
    for p in v.files.keys() {
        let e = r3
            .entries
            .iter()
            .find(|e| e.path == *p)
            .unwrap_or_else(|| panic!("{p} lost"));
        assert_eq!(e.status, Status::Intact, "{p}");
        assert!(e.reconstructed, "{p}");
    }
    let got = extract(&data, bad, &r3.entries, "scan");
    for (p, want) in &v.files {
        assert!(got[p] == *want, "{p} differs after a rebuild");
    }

    // 4. A range of MFT records unrescued: those files are named from their
    //    folder's index and reported unknown; the rest stay intact.
    let lo = mft + 70 * rs; // record 64 is /many itself, whose index names the rest
    let hi = mft + 96 * rs;
    let bad = BadRanges::from_ranges([ByteRange::new(lo, hi)]);
    let r4 = read(&data, bad.clone(), false);
    assert!(r4.details.contains_key("unreadable_mft_records"));
    let unknown: Vec<_> = r4.entries.iter().filter(|e| e.is_unknown()).collect();
    assert!(!unknown.is_empty());
    for e in &unknown {
        assert!(
            e.reconstructed && e.path.starts_with("/many/"),
            "{}",
            e.path
        );
    }
    let intact = r4
        .entries
        .iter()
        .filter(|e| e.status == Status::Intact && e.kind == EntryKind::File)
        .count();
    assert!(
        intact + unknown.len() >= v.files.len() - 2,
        "{intact} + {}",
        unknown.len()
    );
    let got = extract(&data, bad, &r4.entries, "mftbad");
    for (p, b) in &got {
        assert!(v.files.get(p) == Some(b), "{p} differs");
    }

    // 5. Data clusters unrescued: the file is damaged exactly there.
    let e = r
        .entries
        .iter()
        .find(|e| e.path == "/deleted-photo.jpg" || e.path == "/links/original.doc")
        .unwrap();
    let x = e.extents.iter().find(|x| x.disc_offset.is_some()).unwrap();
    let d = x.disc_offset.unwrap();
    let bad = BadRanges::from_ranges([ByteRange::new(d + 512, d + 1024)]);
    let r5 = read(&data, bad.clone(), false);
    let e5 = r5.entries.iter().find(|y| y.path == e.path).unwrap();
    match &e5.status {
        Status::Damaged { bad_bytes, .. } => assert_eq!(*bad_bytes, 512),
        s => panic!("{s:?}"),
    }
    let got = extract(&data, bad, std::slice::from_ref(e5), "databad");
    let mut want = v.files[&e.path].clone();
    want[x.file_offset as usize + 512..x.file_offset as usize + 1024].fill(0);
    assert!(got[&e.path] == want);

    // 6. Compressed file with a damaged compression unit.
    let c = r
        .entries
        .iter()
        .find(|e| e.path == "/Compressed/letter.txt")
        .unwrap();
    assert!(c
        .extents
        .iter()
        .any(|x| x.kind == drivesalvage_discfs::ExtentKind::Synthetic));
    // Where its first compression unit is, from `ntfscluster -F`.
    let o = Command::new("ntfscluster")
        .args(["-F", "/Compressed/letter.txt"])
        .arg(&v.img)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    let lcn: u64 = text
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() == 3 && f[0] == "0")
                .then(|| f[1].parse().ok())
                .flatten()
        })
        .next()
        .unwrap_or_else(|| panic!("{text}"));
    let unit = 16 * cl;
    let bad = BadRanges::from_ranges([ByteRange::new(lcn * cl, lcn * cl + 100)]);
    let r6 = read(&data, bad.clone(), false);
    let c6 = r6
        .entries
        .iter()
        .find(|e| e.path == "/Compressed/letter.txt")
        .unwrap();
    match &c6.status {
        Status::Damaged {
            bad_byte_ranges, ..
        } => {
            assert_eq!(bad_byte_ranges, &vec![ByteRange::new(0, unit)])
        }
        s => panic!("{s:?}"),
    }
    let got = extract(&data, bad, std::slice::from_ref(c6), "compbad");
    let mut want = v.files["/Compressed/letter.txt"].clone();
    want[..unit as usize].fill(0);
    assert!(got["/Compressed/letter.txt"] == want);

    // 7. Random corruption of the MFT never panics or hangs.
    let t = Instant::now();
    for i in 0..300u64 {
        let mut z = data.clone();
        let n = noise(i, 64);
        for k in 0..16 {
            let off = mft + (u64::from(n[k * 4]) | (u64::from(n[k * 4 + 1]) << 8)) * 4 % (256 * rs);
            z[off as usize] ^= n[k * 4 + 2] | 1;
        }
        if i % 3 == 0 {
            // Also tear whole records.
            let off = (mft + u64::from(n[60]) * rs) as usize;
            z[off..off + 512].copy_from_slice(&noise(i + 77, 512));
        }
        let _ = read(&z, BadRanges::new(), true);
    }
    assert!(t.elapsed() < Duration::from_secs(300));
}
