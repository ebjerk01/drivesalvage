// SPDX-License-Identifier: GPL-3.0-or-later
//! Imaging plan tests. These only build argument vectors; nothing is executed.
//!
//! Provenance: our own tests.

use std::ffi::OsString;

use drivesalvage_image::plan::shell_quote;
use drivesalvage_image::{ImageOptions, ImagePlan};

fn strs(argv: &[OsString]) -> Vec<String> {
    argv.iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn default_two_passes() {
    let plan = ImagePlan::new("/dev/sdx", "/mnt/case/disk.img", "/mnt/case/disk.map");
    let passes = plan.passes();
    assert_eq!(passes.len(), 2);
    assert_eq!(passes[0].name, "fast");
    assert_eq!(
        strs(&passes[0].argv),
        [
            "ddrescue",
            "--no-scrape",
            "/dev/sdx",
            "/mnt/case/disk.img",
            "/mnt/case/disk.map"
        ]
    );
    assert_eq!(passes[1].name, "retry");
    assert_eq!(
        strs(&passes[1].argv),
        [
            "ddrescue",
            "--idirect",
            "--retry-passes=3",
            "/dev/sdx",
            "/mnt/case/disk.img",
            "/mnt/case/disk.map"
        ]
    );
}

#[test]
fn options_are_applied_to_every_pass() {
    let opts = ImageOptions {
        program: "/usr/local/bin/ddrescue".into(),
        sector_size: Some(4096),
        retry_passes: 1,
        direct_io_on_retry: false,
        allow_device_dest: true,
        event_log: Some("/mnt/case/events.log".into()),
        // Only consulted by the pre-checks; never reaches ddrescue.
        allow_unverified_placement: true,
        allow_zfs_member: true,
        domain: None,
    };
    let plan = ImagePlan::new("/dev/sdx", "/dev/sdy", "/mnt/case/disk.map").with_options(opts);
    let p = plan.passes();
    let common = [
        "--force",
        "--sector-size=4096",
        "--log-events=/mnt/case/events.log",
    ];
    let mut fast = vec!["/usr/local/bin/ddrescue", "--no-scrape"];
    fast.extend(common);
    fast.extend(["/dev/sdx", "/dev/sdy", "/mnt/case/disk.map"]);
    assert_eq!(strs(&p[0].argv), fast);
    let mut retry = vec!["/usr/local/bin/ddrescue", "--retry-passes=1"];
    retry.extend(common);
    retry.extend(["/dev/sdx", "/dev/sdy", "/mnt/case/disk.map"]);
    assert_eq!(strs(&p[1].argv), retry);
}

#[test]
fn zero_retries_still_scrapes() {
    let opts = ImageOptions {
        retry_passes: 0,
        ..ImageOptions::default()
    };
    let plan = ImagePlan::new("a", "b", "c").with_options(opts);
    assert_eq!(
        strs(&plan.passes()[1].argv),
        ["ddrescue", "--idirect", "--retry-passes=0", "a", "b", "c"]
    );
}

#[test]
fn dash_paths_end_options() {
    let plan = ImagePlan::new("/dev/sdx", "-weird.img", "x.map");
    let argv = strs(&plan.passes()[0].argv);
    assert_eq!(
        argv,
        [
            "ddrescue",
            "--no-scrape",
            "--",
            "/dev/sdx",
            "-weird.img",
            "x.map"
        ]
    );
}

#[test]
fn shell_lines_are_quoted() {
    let plan = ImagePlan::new(
        "/dev/disk/by-id/ata-X_Y",
        "/mnt/my case/it's.img",
        "/mnt/c/d.map",
    );
    assert_eq!(
        plan.passes()[0].shell_line(),
        "ddrescue --no-scrape /dev/disk/by-id/ata-X_Y '/mnt/my case/it'\\''s.img' /mnt/c/d.map"
    );
    assert_eq!(shell_quote("".as_ref()), "''");
    assert_eq!(shell_quote("$HOME".as_ref()), "'$HOME'");
}

#[test]
fn record_serialises() {
    let plan = ImagePlan::new("/dev/sdx", "/mnt/case/disk.img", "/mnt/case/disk.map")
        .with_case_log("/mnt/case/case.jsonl");
    let v = serde_json::to_value(plan.record()).unwrap();
    assert_eq!(v["plan"]["source"], "/dev/sdx");
    assert_eq!(v["plan"]["case_log"], "/mnt/case/case.jsonl");
    assert_eq!(v["plan"]["options"]["retry_passes"], 3);
    assert_eq!(v["passes"][0]["argv"][1], "--no-scrape");
    assert_eq!(v["passes"][1]["name"], "retry");
}
