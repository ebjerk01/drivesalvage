// SPDX-License-Identifier: GPL-3.0-or-later
//! Case log tests (temporary files only).
//!
//! Provenance: our own tests.

mod common;

use std::time::{Duration, UNIX_EPOCH};

use drivesalvage_image::caselog::read_entries;
use drivesalvage_image::{
    preflight, CaseEvent, CaseLog, ImagePlan, LinuxProbe, SmartPhase, SmartSnapshot,
};

#[test]
fn append_only_json_lines() {
    let dir = common::TempDir::new("caselog");
    let path = dir.join("case.jsonl");
    let src = dir.join("source.img");
    std::fs::write(&src, vec![0u8; 4096]).unwrap();
    let plan =
        ImagePlan::new(&src, dir.join("copy.img"), dir.join("copy.map")).with_case_log(&path);
    let report = preflight(&plan, &LinuxProbe::default());

    let mut log = CaseLog::open(&path).unwrap();
    let t = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    log.record_at(t, CaseEvent::Plan, &plan.record()).unwrap();
    log.record(CaseEvent::Preflight, &report).unwrap();
    drop(log);

    // Reopening appends; earlier entries stay.
    let mut log = CaseLog::open(&path).unwrap();
    assert_eq!(log.path(), path.as_path());
    log.record(CaseEvent::Note, "operator: drive clicks on spin-up")
        .unwrap();
    log.record(
        CaseEvent::SmartBefore,
        &serde_json::json!({"reallocated": 12}),
    )
    .unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 4);
    assert!(text.starts_with("{\"v\":1,\"ts\":\"2023-11-14T22:13:20.000Z\",\"event\":\"plan\","));
    let e = read_entries(&path).unwrap();
    assert_eq!(e.len(), 4);
    assert_eq!(e[0]["data"]["passes"][0]["name"], "fast");
    assert_eq!(e[1]["event"], "preflight");
    assert_eq!(e[1]["data"]["resume"], false);
    assert_eq!(e[2]["event"], "note");
    assert_eq!(e[2]["data"], "operator: drive clicks on spin-up");
    assert_eq!(e[3]["event"], "smart-before");
    let ts = e[3]["ts"].as_str().unwrap();
    assert_eq!(ts.len(), 24);
    assert!(ts.ends_with('Z') && ts.as_bytes()[10] == b'T');
}

#[test]
fn refuses_non_regular_files() {
    let dir = common::TempDir::new("caselog-dir");
    let err = CaseLog::open(dir.path()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn corrupt_line_is_reported() {
    let dir = common::TempDir::new("caselog-bad");
    let path = dir.join("case.jsonl");
    std::fs::write(&path, "{\"v\":1}\nnot json\n").unwrap();
    let err = read_entries(&path).unwrap_err();
    assert!(err.to_string().contains("line 2"), "{err}");
}

#[test]
fn smart_snapshots_round_trip() {
    let dir = common::TempDir::new("caselog-smart");
    let path = dir.join("case.jsonl");
    // The shape `drivesalvage logs --json` prints (abridged).
    let logs = serde_json::json!({
        "tool": "drivesalvage",
        "version": "0.0.0",
        "command": "logs",
        "device": "/dev/sdx",
        "interface": "ata",
        "result": {"model": "TEST", "smart": {"attributes": [{"id": 5, "raw": 12}]}}
    });
    let t = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let before = SmartSnapshot::from_logs_output(t, logs.clone()).unwrap();
    assert_eq!(before.device, "/dev/sdx");
    assert_eq!(before.tool_version, "0.0.0");
    assert_eq!(before.taken_at, "2023-11-14T22:13:20.000Z");
    let after = SmartSnapshot::new("/dev/sdx", "0.0.0", logs);

    let mut log = CaseLog::open(&path).unwrap();
    log.record_smart(SmartPhase::Before, &before).unwrap();
    log.record_smart(SmartPhase::After, &after).unwrap();
    drop(log);

    let e = read_entries(&path).unwrap();
    assert_eq!(e[0]["event"], "smart-before");
    assert_eq!(e[1]["event"], "smart-after");
    assert_eq!(
        e[0]["data"]["logs"]["result"]["smart"]["attributes"][0]["raw"],
        12
    );
    let back: SmartSnapshot = serde_json::from_value(e[0]["data"].clone()).unwrap();
    assert_eq!(back, before);
    let back: SmartSnapshot = serde_json::from_value(e[1]["data"].clone()).unwrap();
    assert_eq!(back, after);
}

#[test]
fn smart_snapshot_rejects_other_output() {
    let t = UNIX_EPOCH;
    let identify = serde_json::json!({"command": "identify", "device": "/dev/sdx", "version": "0"});
    assert!(SmartSnapshot::from_logs_output(t, identify).is_err());
    let no_device = serde_json::json!({"command": "logs", "version": "0"});
    assert!(SmartSnapshot::from_logs_output(t, no_device).is_err());
    assert_eq!(SmartPhase::Before.event(), CaseEvent::SmartBefore);
    assert_eq!(SmartPhase::After.event(), CaseEvent::SmartAfter);
}
