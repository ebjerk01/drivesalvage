// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnose (docs/DIAGNOSE.md): what a drive reports about itself, against
//! the drive database, in plain language, with the next safe step. A live
//! diagnosis sends only the read-only identify and log commands that
//! `identify`, `logs` and `optical identify` send; saved JSON files are read
//! without any device.
//!
//! Provenance: original code over the CLI library's `diagnose` command. The
//! sample report below is made up in the JSON shape that `smartctl --json -x`
//! (smartmontools) prints, observed as a black box.

use std::path::{Path, PathBuf};

use drivesalvage_diag::db::Severity;
use drivesalvage_diag::engine::State;
use serde_json::Value;

use crate::Result;

/// The page to continue on, with the device when it is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Next {
    /// `rescue` or `backup`.
    pub page: &'static str,
    pub device: Option<PathBuf>,
    /// The button's label.
    pub label: String,
}

/// A diagnosis as the page shows it.
#[derive(Debug, Clone)]
pub struct View {
    /// The device, or the files the diagnosis came from.
    pub source: String,
    pub optical: bool,
    pub state: State,
    /// One line: the state in plain words.
    pub headline: String,
    pub summary: String,
    /// (severity, title, detail), the worst first.
    pub findings: Vec<(Severity, String, String)>,
    pub recoverable: Vec<String>,
    /// Steps, each with its command line when there is one.
    pub steps: Vec<String>,
    pub do_not: Vec<String>,
    /// Firmware lines (revision, update support, special firmware status).
    pub firmware: Vec<String>,
    pub next: Option<Next>,
    pub seed_data: bool,
}

/// The state's headline.
pub fn headline(s: State) -> &'static str {
    match s {
        State::NoProblemFound => "No problem found",
        State::Degraded => "Degraded: readable now, with warning signs",
        State::Failing => "Failing: copy what you can now",
        State::FirmwareFailure => "Firmware failure: the drive does not show its normal identity",
        State::NoMedium => "No readable disc in the drive",
    }
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(str::to_owned))
        .collect()
}

fn firmware_lines(d: &Value) -> Vec<String> {
    let f = &d["firmware"];
    let mut out = Vec::new();
    if let Some(r) = f["revision"].as_str().filter(|r| !r.is_empty()) {
        out.push(
            match f["revision_source"].as_str().filter(|x| !x.is_empty()) {
                Some(src) => format!("Firmware {r} ({src})"),
                None => format!("Firmware {r}"),
            },
        );
    }
    if let Some(date) = f["optical_firmware_date"].as_str() {
        out.push(format!("Firmware date {date}"));
    }
    if f["ata_download_microcode"].is_object() {
        out.push(format!(
            "Firmware updates: {}",
            if f["ata_download_microcode"]["supported"] == true {
                "the drive accepts them (DOWNLOAD MICROCODE)"
            } else {
                "not supported by the drive"
            }
        ));
    }
    for k in f["known_images"].as_array().into_iter().flatten() {
        out.push(format!(
            "Known image {} (revision {}){}",
            k["id"].as_str().unwrap_or("?"),
            k["revision"].as_str().unwrap_or("?"),
            if k["running"] == true {
                ": running now"
            } else {
                ""
            }
        ));
    }
    let o = &d["optical"];
    if let Some(c) = o["chipset"].as_str() {
        out.push(format!("Chipset {c}"));
    }
    if let Some(r) = o["read_offset"].as_i64() {
        out.push(format!("Audio read offset {r:+} (drive database)"));
    }
    for sp in o["special_firmware"].as_array().into_iter().flatten() {
        let st = match sp["status"].as_str() {
            Some("detected") => "detected",
            Some("not_detected") => "not detected",
            _ => "cannot tell",
        };
        out.push(format!(
            "{}: {st} — {}",
            sp["name"].as_str().unwrap_or("?"),
            sp["reason"].as_str().unwrap_or_default()
        ));
    }
    out.extend(strs(&f["notes"]));
    out
}

/// A diagnosis from `diagnose --json` output. `device` is the live device
/// (None for saved files: the next step then opens the page without one).
pub fn parse(json: &str, device: Option<&Path>) -> Result<View> {
    let v: Value =
        serde_json::from_str(json).map_err(|e| format!("not a diagnosis (JSON: {e})"))?;
    let d = &v["result"];
    let state: State =
        serde_json::from_value(d["state"].clone()).map_err(|e| format!("not a diagnosis: {e}"))?;
    let optical = d["optical"].is_object() || d["facts"]["class"] == "optical";
    let mut findings: Vec<(Severity, String, String)> = d["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            (
                serde_json::from_value(f["severity"].clone()).unwrap_or(Severity::Info),
                f["title"].as_str().unwrap_or_default().to_owned(),
                f["detail"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    findings.sort_by_key(|f| std::cmp::Reverse(f.0));
    let next = match (state, optical) {
        (State::FirmwareFailure, _) | (State::NoMedium, _) => None,
        (_, true) => Some(Next {
            page: "backup",
            device: device.map(Path::to_path_buf),
            label: "Back Up This Disc…".into(),
        }),
        (_, false) => Some(Next {
            page: "rescue",
            device: device.map(Path::to_path_buf),
            label: "Rescue This Disk…".into(),
        }),
    };
    let source = match device {
        Some(p) => p.display().to_string(),
        None => strs(&v["inputs"]).join(", "),
    };
    Ok(View {
        source,
        optical,
        state,
        headline: headline(state).into(),
        summary: d["summary"].as_str().unwrap_or_default().to_owned(),
        findings,
        recoverable: strs(&d["recoverable"]),
        steps: d["next_steps"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|s| {
                let t = s["text"].as_str().unwrap_or_default();
                match s["command"].as_str() {
                    Some(c) => format!("{t}\n    {c}"),
                    None => t.to_owned(),
                }
            })
            .collect(),
        do_not: strs(&d["do_not"]),
        firmware: firmware_lines(d),
        next,
        seed_data: d["uses_seed_data"] == true,
    })
}

fn run(argv: Vec<String>, device: Option<&Path>) -> Result<View> {
    let d = drivesalvage::api::run(&argv);
    if d.out.trim_start().starts_with('{') {
        return parse(&d.out, device);
    }
    Err(crate::human::error(if d.err.trim().is_empty() {
        "the diagnosis failed"
    } else {
        &d.err
    }))
}

/// Diagnose a device (identify and logs only, read-only).
pub fn device(dev: &Path) -> Result<View> {
    run(
        vec![
            "diagnose".into(),
            dev.display().to_string(),
            "--json".into(),
        ],
        Some(dev),
    )
}

/// Diagnose saved outputs (`identify`, `logs`, `optical identify`,
/// `smartctl --json -x`, an earlier diagnosis) of one drive.
pub fn files(paths: &[PathBuf]) -> Result<View> {
    let mut a = vec!["diagnose".to_owned(), "--from-json".to_owned()];
    a.extend(paths.iter().map(|p| p.display().to_string()));
    a.push("--json".into());
    run(a, None)
}

/// `firmware identify DEVICE` as text (read-only identify).
pub fn firmware_text(dev: &Path) -> String {
    let d = drivesalvage::api::run(&[
        "firmware".into(),
        "identify".into(),
        dev.display().to_string(),
    ]);
    if !d.out.trim().is_empty() {
        d.out
    } else {
        crate::human::error(&d.err)
    }
}

/// A made-up `smartctl --json -x` report of a failing disk (pending
/// sectors and a failed self-test), for tests, demos and screenshots.
pub const DEMO_SMARTCTL: &str = r#"{"smartctl":{"version":[7,4]},"device":{"name":"/dev/sdX","protocol":"ATA"},
"model_name":"DEMO HDD 1TB","serial_number":"DEMO-0001","firmware_version":"DM01",
"user_capacity":{"bytes":1000204886016},"rotation_rate":7200,"power_on_time":{"hours":23110},
"smart_status":{"passed":true},
"ata_smart_attributes":{"table":[
 {"id":5,"name":"Reallocated_Sector_Ct","value":180,"worst":180,"thresh":140,"raw":{"value":312}},
 {"id":197,"name":"Current_Pending_Sector","value":200,"worst":200,"thresh":0,"raw":{"value":24}},
 {"id":198,"name":"Offline_Uncorrectable","value":200,"worst":200,"thresh":0,"raw":{"value":16}}]},
"ata_smart_self_test_log":{"standard":{"table":[{"type":{"string":"Extended offline"},
 "status":{"value":121,"string":"Completed: read failure"},"lifetime_hours":23090,"lba":123456}]}}}"#;

/// The whole diagnosis as text (Copy, and the details view).
pub fn render(v: &View) -> String {
    let mut out = vec![format!("{} — {}", v.source, v.headline), v.summary.clone()];
    let mut section = |title: &str, lines: &[String]| {
        if !lines.is_empty() {
            out.push(String::new());
            out.push(title.to_owned());
            out.extend(lines.iter().map(|l| format!("  • {l}")));
        }
    };
    let findings: Vec<String> = v
        .findings
        .iter()
        .map(|(s, t, d)| format!("[{s:?}] {t}: {d}"))
        .collect();
    section("Findings", &findings);
    section("What can be recovered", &v.recoverable);
    section("Next steps", &v.steps);
    section("Do not", &v.do_not);
    section("Firmware", &v.firmware);
    if v.seed_data {
        out.push(String::new());
        out.push("The drive database is seed data: a small, cited start.".into());
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_vdrive::{in_process, DriveConfig, MediaKind, Medium, VirtualDrive};

    #[test]
    fn an_optical_drive_with_a_disc_leads_to_a_backup() {
        let tmp = std::env::temp_dir().join(format!("ds-ui-diag-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let iso = tmp.join("d.iso");
        std::fs::write(&iso, vec![0u8; 2048 * 64]).unwrap();
        let m = Medium::open(&iso, Some(MediaKind::DvdRom)).unwrap();
        let mut t = in_process(VirtualDrive::with_medium(DriveConfig::default(), m));
        let d = drivesalvage::diagnose::diagnose_optical_with(&mut t, "/dev/sr-virtual", true);
        let dev = Path::new("/dev/sr-virtual");
        let v = parse(&d.out, Some(dev)).unwrap();
        assert!(v.optical);
        assert_eq!(v.state, State::NoProblemFound, "{}", render(&v));
        let next = v.next.clone().unwrap();
        assert_eq!(next.page, "backup");
        assert_eq!(next.device.as_deref(), Some(dev));
        assert!(!v.firmware.is_empty(), "{:?}", v.firmware);
        // The same diagnosis saved and read back: no device, same verdict.
        let saved = tmp.join("diag.json");
        std::fs::write(&saved, &d.out).unwrap();
        let w = files(&[saved]).unwrap();
        assert_eq!(w.state, v.state);
        assert!(w.next.as_ref().unwrap().device.is_none());
        assert!(render(&w).contains("No problem found"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_saved_report_of_a_failing_disk() {
        let tmp = std::env::temp_dir().join(format!("ds-ui-diag-s-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let f = tmp.join("smart.json");
        std::fs::write(&f, DEMO_SMARTCTL).unwrap();
        let v = files(&[f]).unwrap();
        assert!(!v.optical);
        assert_eq!(v.state, State::Failing, "{}", render(&v));
        assert!(!v.findings.is_empty() && !v.steps.is_empty() && !v.do_not.is_empty());
        let next = v.next.unwrap();
        assert_eq!((next.page, next.device), ("rescue", None));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn hostile_input_is_an_error() {
        assert!(parse("", None).is_err());
        assert!(parse("{\"result\": {\"state\": \"melted\"}}", None).is_err());
        assert!(parse("[1,2", None).is_err());
        assert!(files(&[PathBuf::from("/nonexistent/ds-ui.json")]).is_err());
        assert_eq!(headline(State::NoMedium), "No readable disc in the drive");
    }
}
