// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests of `diagnose`, `firmware` and `db` on generated data only: canned
//! identify/log replies through the mock transport, the virtual optical drive
//! and archives built here.
//!
//! Provenance: original code.

use super::*;
use crate::collect::tests::{ata_identify_data, nvme_ctrl_data};
use crate::testutil::TempDir;
use drivesalvage_transport::mock::{MockReply, MockTransport};
use drivesalvage_transport::nvme as tn;
use drivesalvage_transport::{AtaCommand, NvmeAdminCommand};

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| (*x).to_string()).collect()
}

/// SMART READ DATA with power-on hours and, optionally, pending sectors.
fn smart_data(pending: u64) -> Vec<u8> {
    let mut b = vec![0u8; 512];
    b[0] = 1;
    let mut put = |slot: usize, id: u8, raw: u64| {
        let o = 2 + slot * 12;
        b[o] = id;
        b[o + 1] = 0x32;
        b[o + 3] = 100;
        b[o + 4] = 100;
        b[o + 5..o + 11].copy_from_slice(&raw.to_le_bytes()[..6]);
    };
    put(0, 9, 12_000);
    put(1, 197, pending);
    put(2, 5, 0);
    // Byte 511 makes the page sum to zero (ATA8-ACS SMART data checksum).
    let sum = b[..511].iter().fold(0u8, |a, x| a.wrapping_add(*x));
    b[511] = sum.wrapping_neg();
    b
}

/// A SATA SSD; every log command beyond SMART is refused by the mock.
fn ata_mock(pending: u64) -> MockTransport {
    MockTransport::new()
        .on_ata(
            AtaCommand::identify_device(),
            MockReply::Data(ata_identify_data(true)),
        )
        .on_ata(
            AtaCommand::smart_read_data(),
            MockReply::Data(smart_data(pending)),
        )
        .on_ata(
            AtaCommand::smart_read_log(0x06),
            MockReply::Data(vec![0; 512]),
        )
}

fn nvme_mock(critical_warning: u8) -> MockTransport {
    let mut ns = vec![0u8; 4096];
    ns[0..8].copy_from_slice(&1_000_215_216u64.to_le_bytes());
    ns[8..16].copy_from_slice(&1_000_215_216u64.to_le_bytes());
    ns[128..132].copy_from_slice(&0x0009_0000u32.to_le_bytes()); // LBA format 0: 512 bytes
    let mut smart = vec![0u8; 512];
    smart[0] = critical_warning;
    smart[1..3].copy_from_slice(&313u16.to_le_bytes());
    smart[3] = 100;
    smart[4] = 10;
    smart[5] = 4;
    smart[128..136].copy_from_slice(&900u64.to_le_bytes());
    let mut fw = vec![0u8; 512];
    fw[0] = 1;
    fw[8..16].copy_from_slice(b"EXA7301Q");
    MockTransport::new()
        .on_nvme(
            NvmeAdminCommand::identify(tn::CNS_CONTROLLER, 0),
            MockReply::Data(nvme_ctrl_data()),
        )
        .on_nvme(
            NvmeAdminCommand::identify(tn::CNS_NAMESPACE, 1),
            MockReply::Data(ns),
        )
        .on_nvme(
            NvmeAdminCommand::get_log_page(tn::LID_SMART, tn::NSID_ALL, 512),
            MockReply::Data(smart),
        )
        .on_nvme(
            NvmeAdminCommand::get_log_page(tn::LID_ERROR, tn::NSID_ALL, 4096),
            MockReply::Data(vec![0; 4096]),
        )
        .on_nvme(
            NvmeAdminCommand::get_log_page(tn::LID_FW_SLOT, tn::NSID_ALL, 512),
            MockReply::Data(fw),
        )
}

fn result(d: &Done) -> Value {
    let v: Value =
        serde_json::from_str(&d.out).unwrap_or_else(|e| panic!("not JSON ({e}): {}", d.out));
    v["result"].clone()
}

/// Every command a diagnosis suggests is one this build accepts.
fn assert_commands_parse(r: &Value) {
    let steps = r["next_steps"].as_array().expect("next_steps");
    let mut n = 0;
    for st in steps {
        let Some(c) = st["command"].as_str() else {
            continue;
        };
        let words: Vec<String> = c.split_whitespace().map(str::to_string).collect();
        assert_eq!(words[0], "drivesalvage", "{c}");
        if let Err(e) = crate::args::parse(&words[1..]) {
            panic!("suggested command does not parse: {c}: {e}");
        }
        n += 1;
    }
    assert!(n > 0, "no command suggested: {r}");
}

/// Writes the documents a live run collected and returns their paths.
fn save(dir: &TempDir, docs: &[(String, Value)]) -> Vec<String> {
    docs.iter()
        .enumerate()
        .map(|(i, (_, v))| {
            let p = dir.join(&format!("doc{i}.json"));
            std::fs::write(&p, serde_json::to_string_pretty(v).unwrap()).unwrap();
            p.display().to_string()
        })
        .collect()
}

// ------------------------------------------------------------------ parsing

#[test]
fn parse_diagnose_targets() {
    let a = parse_diagnose(&s(&["/dev/sdz", "--json", "--type", "nvme"]))
        .unwrap()
        .unwrap();
    assert_eq!(a.target.device, Some(PathBuf::from("/dev/sdz")));
    assert_eq!(a.target.kind, Some(Kind::Nvme));
    assert!(a.json);
    let a = parse_diagnose(&s(&["--from-json", "a.json", "b.json", "--timeout=5"]))
        .unwrap()
        .unwrap();
    assert_eq!(a.target.from_json.len(), 2);
    assert_eq!(a.target.timeout_s, 5);
    assert!(parse_diagnose(&s(&["--help"])).unwrap().is_none());
    for bad in [
        &[][..],
        &["/dev/sda", "/dev/sdb"][..],
        &["/dev/sda", "--from-json", "x"][..],
        &["--from-json"][..],
        &["/dev/sda", "--type", "floppy"][..],
        &["/dev/sda", "--timeout", "0"][..],
        &["/dev/sda", "--frobnicate"][..],
        &["/dev/sda", "--type"][..],
    ] {
        assert!(parse_diagnose(&s(bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn parse_firmware_and_db() {
    let Some(FirmwareCmd::HashPackage(h)) = parse_firmware(&s(&[
        "hash-package",
        "pkg.zip",
        "--extract",
        "out",
        "--force",
        "--min-size",
        "1024",
        "--max-depth",
        "2",
        "--progress",
        "jsonl",
        "--json",
    ]))
    .unwrap() else {
        panic!("hash-package")
    };
    assert_eq!(h.package, PathBuf::from("pkg.zip"));
    assert!(h.force && h.json);
    assert_eq!(h.max_depth, Some(2));
    assert_eq!(h.progress, ProgressMode::Jsonl);
    assert!(h.min_size.is_some());
    let Some(FirmwareCmd::Match(m)) = parse_firmware(&s(&[
        "match",
        "/dev/nvme9n1",
        "--sha256",
        &"AB".repeat(32),
        "--package",
        "p.cab",
    ]))
    .unwrap() else {
        panic!("match")
    };
    assert_eq!(m.hashes, vec!["ab".repeat(32)]);
    assert_eq!(m.packages.len(), 1);
    for bad in [
        &[][..],
        &["flash"][..],
        &["hash-package"][..],
        &["hash-package", "a", "b"][..],
        &["hash-package", "a", "--force"][..],
        &["hash-package", "a", "--max-depth", "99"][..],
        &["hash-package", "a", "--progress", "loud"][..],
        &["match", "/dev/x", "--sha256", "abc"][..],
        &["match"][..],
        &["identify"][..],
    ] {
        assert!(parse_firmware(&s(bad)).is_err(), "{bad:?}");
    }
    assert_eq!(
        parse_db(&s(&["list", "--kind", "optical_drive", "--json"])).unwrap(),
        Some(DbCmd::List {
            kind: Some("optical_drive".into()),
            json: true
        })
    );
    assert!(matches!(
        parse_db(&s(&["validate", "db"])).unwrap(),
        Some(DbCmd::Validate { dir: Some(_), .. })
    ));
    for bad in [
        &[][..],
        &["drop"][..],
        &["show"][..],
        &["list", "x"][..],
        &["list", "--kind"][..],
    ] {
        assert!(parse_db(&s(bad)).is_err(), "{bad:?}");
    }
}

// -------------------------------------------------------------- live (mock)

#[test]
fn ata_live_sends_identify_once_and_only_identify_and_log_commands() {
    let mut t = ata_mock(0);
    let d = diagnose_disk_with(&mut t, Kind::Ata, None, "/dev/mock", true);
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    let sent = t.sent();
    assert_eq!(
        sent.iter().filter(|c| **c == "IDENTIFY DEVICE").count(),
        1,
        "{sent:?}"
    );
    for c in sent {
        assert!(
            *c == "IDENTIFY DEVICE" || c.starts_with("SMART READ") || c.starts_with("READ LOG EXT"),
            "diagnose sent {c}"
        );
    }
    let r = result(&d);
    assert_eq!(r["state"], "no_problem_found");
    assert_eq!(r["facts"]["model"], "Samsung SSD 870 EVO 1TB");
    assert_commands_parse(&r);
    let all = d.out.to_string();
    assert!(all.contains("drivesalvage image /dev/mock"), "{all}");
}

#[test]
fn ata_pending_sectors_are_reported_with_image_first_advice() {
    let mut t = ata_mock(24);
    let d = diagnose_disk_with(&mut t, Kind::Ata, None, "/dev/mock", false);
    assert_eq!(d.code, 1, "{}{}", d.out, d.err);
    assert!(d.out.contains("/dev/mock"));
    assert!(d.out.to_lowercase().contains("fsck"), "{}", d.out);
    assert!(d.out.contains("drivesalvage image"), "{}", d.out);
}

#[test]
fn identify_failure_is_actionable() {
    let mut t = MockTransport::new();
    let d = diagnose_disk_with(&mut t, Kind::Ata, None, "/dev/mock", false);
    assert_eq!(d.code, 1);
    assert!(
        d.err.contains("IDENTIFY DEVICE failed") && d.err.contains("--type"),
        "{}",
        d.err
    );
    assert_eq!(t.sent(), &["IDENTIFY DEVICE"]);
}

#[test]
fn nvme_read_only_warning_is_failing() {
    let mut t = nvme_mock(0x08);
    let d = diagnose_disk_with(&mut t, Kind::Nvme, None, "/dev/nvme-mock", true);
    assert_eq!(d.code, 1, "{}{}", d.out, d.err);
    let r = result(&d);
    assert_ne!(r["state"], "no_problem_found");
    assert_commands_parse(&r);
    assert_eq!(
        t.sent()
            .iter()
            .filter(|c| c.contains("Identify Controller"))
            .count(),
        1,
        "{:?}",
        t.sent()
    );
    let mut t = nvme_mock(0);
    let d = diagnose_disk_with(&mut t, Kind::Nvme, None, "/dev/nvme-mock", true);
    assert_eq!(d.code, 0, "{}{}", d.out, d.err);
    let r = result(&d);
    assert_eq!(r["facts"]["firmware"], "EXA7301Q");
}

#[test]
fn optical_on_the_virtual_drive() {
    use drivesalvage_vdrive::{in_process, DriveConfig, VirtualDrive};
    let mut t = in_process(VirtualDrive::new(DriveConfig::default()));
    let d = diagnose_optical_with(&mut t, "vdrive", true);
    assert!(d.code <= 1, "{}{}", d.out, d.err);
    let r = result(&d);
    assert_eq!(r["facts"]["class"], "optical");
    assert!(r["optical"].is_object(), "{r}");
    // The default virtual drive holds a disc: the read plan must parse.
    if r["state"] != "no_medium" {
        assert_commands_parse(&r);
    }
    let human = diagnose_optical_with(
        &mut in_process(VirtualDrive::new(DriveConfig::default())),
        "vdrive",
        false,
    );
    assert!(human.out.contains("vdrive"), "{}", human.out);
}

// ---------------------------------------------------------- saved outputs

#[test]
fn from_json_matches_the_live_run() {
    let tmp = TempDir::new("diag-json");
    for (kind, mut t) in [(Kind::Ata, ata_mock(24)), (Kind::Nvme, nvme_mock(0x08))] {
        let docs = collect_disk(&mut t, kind, None, "/dev/mock").unwrap();
        let live = facts::from_documents(&docs).unwrap();
        let live = engine::diagnose(&live, Db::builtin(), DEVICE_PLACEHOLDER);
        let mut args = vec!["--from-json".to_string()];
        args.extend(save(&tmp, &docs));
        args.push("--json".into());
        let d = run_diagnose(&args);
        assert_eq!(d.code, 1, "{}{}", d.out, d.err);
        let r = result(&d);
        assert_eq!(r["state"], serde_json::to_value(live.state).unwrap());
        assert_commands_parse(&r);
        assert_eq!(
            r["next_steps"],
            serde_json::to_value(&live.next_steps).unwrap()
        );
        // A saved diagnosis is itself an input.
        let p = tmp.join("diagnosis.json");
        std::fs::write(&p, &d.out).unwrap();
        let again = run_diagnose(&s(&["--from-json", p.to_str().unwrap(), "--json"]));
        assert_eq!(result(&again)["state"], r["state"], "{}", again.err);
        // firmware identify from the same files
        let mut fa = vec!["identify".to_string()];
        fa.extend(args.iter().cloned());
        let f = run_firmware(&fa);
        assert_eq!(f.code, 0, "{}", f.err);
        assert!(result(&f)["firmware"].is_object());
    }
}

#[test]
fn from_json_refuses_bad_input() {
    let tmp = TempDir::new("diag-bad");
    let p = tmp.join("x.json");
    std::fs::write(&p, "{\"tool\": 5").unwrap();
    let d = run_diagnose(&s(&["--from-json", p.to_str().unwrap()]));
    assert_eq!(d.code, 1);
    assert!(d.err.contains("not JSON"), "{}", d.err);
    let d = run_diagnose(&s(&[
        "--from-json",
        tmp.join("missing.json").to_str().unwrap(),
    ]));
    assert_eq!(d.code, 1);
    std::fs::write(&p, "[1,2,3]").unwrap();
    let d = run_diagnose(&s(&["--from-json", p.to_str().unwrap()]));
    assert_eq!(d.code, 1, "{}", d.out);
    // Truncated and bit-flipped saved outputs never panic.
    let mut t = ata_mock(3);
    let docs = collect_disk(&mut t, Kind::Ata, None, "/dev/mock").unwrap();
    let text = serde_json::to_string(&docs[1].1).unwrap();
    let mut seed = 0x9e37_79b9_u32;
    for i in 0..300 {
        let mut b = text.clone().into_bytes();
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let at = seed as usize % b.len();
        if i % 2 == 0 {
            b.truncate(at);
        } else {
            b[at] ^= 1 << (seed % 8);
        }
        std::fs::write(&p, &b).unwrap();
        let _ = run_diagnose(&s(&["--from-json", p.to_str().unwrap(), "--json"]));
    }
}

// ---------------------------------------------------------------- firmware

fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// A stored (uncompressed) zip archive.
fn zip(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in members {
        let off = out.len() as u32;
        let crc = crc32(data);
        let mut h = Vec::new();
        h.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        h.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        h.extend_from_slice(&crc.to_le_bytes());
        h.extend_from_slice(&(data.len() as u32).to_le_bytes());
        h.extend_from_slice(&(data.len() as u32).to_le_bytes());
        h.extend_from_slice(&(name.len() as u16).to_le_bytes());
        h.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 12]);
        central.extend_from_slice(&off.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&(members.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

fn noise(n: usize, mut x: u64) -> Vec<u8> {
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn package(tmp: &TempDir) -> (PathBuf, String) {
    let image = noise(64 * 1024, 7);
    let p = tmp.join("update.zip");
    std::fs::write(
        &p,
        zip(&[
            ("readme.txt", b"Flash with the vendor tool.\n"),
            ("fw/EXA7302Q.bin", &image),
        ]),
    )
    .unwrap();
    (p, carve::sha256_hex(&image))
}

#[test]
fn hash_package_lists_extracts_and_prints_entries() {
    let tmp = TempDir::new("diag-pkg");
    let (p, want) = package(&tmp);
    let ps = p.to_str().unwrap();
    let d = run_firmware(&s(&["hash-package", ps, "--json", "--progress", "none"]));
    assert_eq!(d.code, 0, "{}", d.err);
    let r = result(&d);
    let nodes = r["nodes"].as_array().unwrap();
    let cands: Vec<&Value> = nodes.iter().filter(|n| n["candidate"] == true).collect();
    assert_eq!(cands.len(), 1, "{r}");
    assert_eq!(cands[0]["sha256"], want.as_str());
    assert!(nodes
        .iter()
        .any(|n| n["path"].as_str().unwrap().ends_with("readme.txt") && n["candidate"] == false));

    let human = run_firmware(&s(&["hash-package", ps, "--progress", "none"]));
    assert!(human.out.contains(&want), "{}", human.out);

    let Some(FirmwareCmd::HashPackage(h)) =
        parse_firmware(&s(&["hash-package", ps, "--progress", "jsonl"])).unwrap()
    else {
        panic!("hash-package")
    };
    let mut live = Vec::new();
    let jl = hash_package_with(&h, &mut live);
    let live = String::from_utf8(live).unwrap();
    let first: Value = serde_json::from_str(live.lines().next().unwrap()).unwrap();
    assert_eq!(first["type"], "progress", "{live}");
    assert!(live
        .lines()
        .all(|l| serde_json::from_str::<Value>(l).is_ok()));
    assert_eq!(jl.out.lines().count(), 1, "{}", jl.out);
    let last: Value = serde_json::from_str(&jl.out).unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["command"], "firmware hash-package");

    let out = tmp.join("carved");
    let os = out.to_str().unwrap();
    let d = run_firmware(&s(&[
        "hash-package",
        ps,
        "--extract",
        os,
        "--progress",
        "none",
    ]));
    assert_eq!(d.code, 0, "{}", d.err);
    let files: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(carve::sha256_hex(&std::fs::read(&files[0]).unwrap()), want);
    let again = run_firmware(&s(&[
        "hash-package",
        ps,
        "--extract",
        os,
        "--progress",
        "none",
    ]));
    assert_eq!(again.code, 1);
    assert!(again.err.contains("--force"), "{}", again.err);
    let forced = run_firmware(&s(&[
        "hash-package",
        ps,
        "--extract",
        os,
        "--force",
        "--progress",
        "none",
    ]));
    assert_eq!(forced.code, 0, "{}", forced.err);

    // --db-entry prints YAML that parses but cannot be committed unedited.
    let e = run_firmware(&s(&[
        "hash-package",
        ps,
        "--db-entry",
        "--progress",
        "none",
    ]));
    assert!(e.out.contains(&want));
    let (db, errors) = Db::from_sources([("firmware/new.yaml", e.out.as_str())]);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(db.firmware.len(), 1);
    assert!(db.validate().iter().any(|e| e.message.contains("FILL-IN")));

    assert_eq!(
        run_firmware(&s(&[
            "hash-package",
            tmp.join("none.zip").to_str().unwrap()
        ]))
        .code,
        1
    );
}

#[test]
fn firmware_match_reports_unknown_without_db_hashes() {
    let tmp = TempDir::new("diag-match");
    let (p, want) = package(&tmp);
    let mut t = nvme_mock(0);
    let docs = collect_disk(&mut t, Kind::Nvme, None, "/dev/mock").unwrap();
    let mut args = s(&[
        "match",
        "--package",
        p.to_str().unwrap(),
        "--sha256",
        &"0".repeat(64),
        "--json",
        "--from-json",
    ]);
    args.extend(save(&tmp, &docs));
    let d = run_firmware(&args);
    assert_eq!(d.code, 0, "{}", d.err);
    let r = result(&d);
    let c = r["candidates"].as_array().unwrap();
    assert_eq!(c.len(), 2, "{r}");
    assert!(c.iter().any(|m| m["candidate"]["sha256"] == want.as_str()));
    assert!(c.iter().all(|m| m["verdict"] == "unknown"), "{r}");
    assert!(!r["conclusion"].as_str().unwrap().is_empty());
}

// --------------------------------------------------------------------- db

#[test]
fn db_commands() {
    let v = run_db(&s(&["validate"]));
    assert_eq!(v.code, 0, "{}", v.out);
    assert!(v.out.contains("all valid"));
    let l = run_db(&s(&["list", "--json"]));
    assert_eq!(l.code, 0);
    let entries = result(&l);
    assert_eq!(entries.as_array().unwrap().len(), Db::builtin().len());
    let l = run_db(&s(&["list", "--kind", "optical_drive"]));
    assert!(l.out.contains("asus-bw-16d1ht"), "{}", l.out);
    let sh = run_db(&s(&["show", "asus-bw-16d1ht"]));
    assert_eq!(sh.code, 0, "{}", sh.err);
    assert!(sh.out.contains("read_offset: 6"), "{}", sh.out);
    let sh = run_db(&s(&["show", "crucial-m4-5184-hours", "--json"]));
    assert_eq!(result(&sh)["kind"], "failure_modes");
    assert_eq!(run_db(&s(&["show", "no-such-entry"])).code, 1);

    let tmp = TempDir::new("diag-db");
    std::fs::write(
        tmp.join("bad.yaml"),
        "schema: 1\ncontrollers:\n  - id: Bad Id\n",
    )
    .unwrap();
    let v = run_db(&s(&["validate", tmp.path().to_str().unwrap()]));
    assert_eq!(v.code, 1, "{}", v.out);
    assert!(v.out.contains("bad.yaml"), "{}", v.out);
    let empty = TempDir::new("diag-db-empty");
    assert_eq!(
        run_db(&s(&["validate", empty.path().to_str().unwrap()])).code,
        1
    );
}
