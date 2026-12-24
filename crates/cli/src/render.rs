// SPDX-License-Identifier: GPL-3.0-or-later
//! Human-readable output.
//!
//! Provenance: original code. It formats values that the `drivesalvage-core`
//! parsers (ACS-4, NVMe, MMC; see their provenance notes) have already decoded.

use std::fmt::Write;

use drivesalvage_core::ata::identify::{Integrity, Rotation};
use drivesalvage_core::guess::{Confidence, Guess};

use crate::collect::{AtaIdentify, AtaLogs, NvmeIdentify, NvmeLogs, Report, StepError};

/// Decimal size with two decimals, e.g. "1.00 TB".
pub fn human_bytes(n: u128) -> String {
    const UNITS: [&str; 7] = ["B", "kB", "MB", "GB", "TB", "PB", "EB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u + 1 < UNITS.len() {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
}

/// A device-statistics temperature. Some firmware sets the valid flag on garbage
/// (seen 2026-12-19: -97 C and -65 C averages on a failing budget SSD): show the
/// value the drive reported, but say when it cannot be a real temperature.
fn celsius_text(c: i8) -> String {
    if (-60..=125).contains(&c) {
        format!("{c} C")
    } else {
        format!("{c} C (implausible; the drive marks it valid)")
    }
}

fn yes(b: bool) -> &'static str {
    if b {
        "yes"
    } else {
        "no"
    }
}

pub(crate) fn line(out: &mut String, label: &str, value: impl std::fmt::Display) {
    let _ = writeln!(out, "{:<22}{value}", format!("{label}:"));
}

fn guess(out: &mut String, g: &Guess) {
    let conf = match g.confidence {
        Confidence::Low => "low",
        Confidence::Medium => "medium",
        Confidence::High => "high",
    };
    let fam = g.family.as_deref().unwrap_or("unknown");
    line(
        out,
        "Controller (GUESS)",
        format!("{fam} [confidence: {conf}]"),
    );
    line(out, "  basis", &g.basis);
}

fn list(out: &mut String, title: &str, items: &[String]) {
    if !items.is_empty() {
        let _ = writeln!(out, "{title}:");
        for i in items {
            let _ = writeln!(out, "  - {i}");
        }
    }
}

fn errors(out: &mut String, errs: &[StepError]) {
    if !errs.is_empty() {
        let _ = writeln!(out, "Failed steps:");
        for e in errs {
            let _ = writeln!(out, "  - {}: {}", e.step, e.error);
        }
    }
}

pub fn render(r: &Report) -> String {
    match r {
        Report::AtaIdentify(r) => ata_identify(r),
        Report::NvmeIdentify(r) => nvme_identify(r),
        Report::AtaLogs(r) => ata_logs(r),
        Report::NvmeLogs(r) => nvme_logs(r),
        Report::ScsiIdentify(r) => crate::scsidisk::render_identify(r),
        Report::ScsiLogs(r) => crate::scsidisk::render_logs(r),
    }
}

fn ata_identify(r: &AtaIdentify) -> String {
    let id = &r.identify;
    let mut o = String::new();
    line(&mut o, "Model", &id.model);
    line(&mut o, "Serial", &id.serial);
    line(&mut o, "Firmware", &id.firmware);
    line(
        &mut o,
        "Capacity",
        format!(
            "{} ({} bytes, {} sectors)",
            human_bytes(id.capacity_bytes),
            id.capacity_bytes,
            id.capacity_sectors
        ),
    );
    line(
        &mut o,
        "  LBA28 / LBA48",
        format!(
            "{} / {}",
            id.lba28_sectors,
            if id.lba48_supported {
                id.lba48_sectors.to_string()
            } else {
                "not supported".to_string()
            }
        ),
    );
    line(
        &mut o,
        "Sector size",
        format!(
            "{} B logical, {} B physical",
            id.logical_sector_size, id.physical_sector_size
        ),
    );
    let media = match id.rotation {
        Rotation::NotReported => "rotation rate not reported".to_string(),
        Rotation::NonRotating => "solid state (non-rotating)".to_string(),
        Rotation::Rpm(r) => format!("rotating, {r} rpm"),
        Rotation::Reserved(v) => format!("reserved rotation value {v:04x}h"),
    };
    line(&mut o, "Media", media);
    line(
        &mut o,
        "TRIM",
        if id.trim_supported {
            format!("supported (DRAT: {}, RZAT: {})", yes(id.drat), yes(id.rzat))
        } else {
            "not supported".to_string()
        },
    );
    line(
        &mut o,
        "WWN",
        id.wwn
            .map_or("not reported".to_string(), |w| format!("{w:016x}")),
    );
    if let Some(s) = &id.sata {
        line(
            &mut o,
            "SATA",
            format!(
                "max {}, current {}",
                s.max_speed().unwrap_or("unknown"),
                s.current_speed().unwrap_or("not reported")
            ),
        );
    }
    if let Some(c) = &r.connection {
        line(&mut o, "Connection", c);
    }
    line(
        &mut o,
        "ATA version",
        id.major_version.unwrap_or("not reported"),
    );
    line(
        &mut o,
        "SMART",
        format!(
            "supported: {}, enabled: {}, self-test log: {}, error log: {}",
            yes(id.smart_supported),
            yes(id.smart_enabled),
            yes(id.smart_self_test_supported),
            yes(id.smart_error_log_supported)
        ),
    );
    line(&mut o, "GP logging", yes(id.gpl_supported));
    let integ = match id.integrity {
        Integrity::Valid { checksum } => format!("valid (checksum {checksum:02x}h)"),
        Integrity::Invalid { stored, expected } => {
            format!("INVALID (stored {stored:02x}h, expected {expected:02x}h)")
        }
        Integrity::NotProvided { signature } => {
            format!("not provided (signature byte {signature:02x}h)")
        }
    };
    line(&mut o, "Integrity word", integ);
    list(&mut o, "Anomalies", &id.anomalies);
    guess(&mut o, &r.controller_guess);
    o
}

fn nvme_identify(r: &NvmeIdentify) -> String {
    let c = &r.controller;
    let mut o = String::new();
    line(&mut o, "Model", &c.model);
    line(&mut o, "Serial", &c.serial);
    line(&mut o, "Firmware", &c.firmware);
    line(
        &mut o,
        "PCI vendor",
        format!("{:04x} ({})", c.vid, r.pci_vendor_name.unwrap_or("unknown")),
    );
    line(
        &mut o,
        "PCI subsystem vendor",
        format!(
            "{:04x} ({})",
            c.ssvid,
            r.pci_subsystem_vendor_name.unwrap_or("unknown")
        ),
    );
    line(&mut o, "IEEE OUI", c.oui_string());
    line(
        &mut o,
        "NVMe version",
        c.version_string()
            .unwrap_or_else(|| "not reported (1.0?)".to_string()),
    );
    line(
        &mut o,
        "Firmware slots",
        format!(
            "{} (slot 1 read-only: {}, activation without reset: {})",
            c.frmw.slots,
            yes(c.frmw.slot1_read_only),
            yes(c.frmw.activation_without_reset)
        ),
    );
    if c.total_capacity_bytes != 0 {
        line(
            &mut o,
            "Total NVM capacity",
            format!(
                "{} ({} bytes)",
                human_bytes(c.total_capacity_bytes),
                c.total_capacity_bytes
            ),
        );
    }
    line(&mut o, "Namespaces", c.namespaces);
    line(&mut o, "Error log entries", c.error_log_entries);
    if !c.subnqn.is_empty() {
        line(&mut o, "Subsystem NQN", &c.subnqn);
    }
    list(&mut o, "Controller anomalies", &c.anomalies);
    if let (Some(nsid), Some(ns)) = (r.namespace_id, &r.namespace) {
        let _ = writeln!(o, "Namespace {nsid}:");
        line(
            &mut o,
            "  Size",
            match ns.size_bytes {
                Some(b) => format!("{} ({b} bytes, {} LBAs)", human_bytes(b), ns.nsze),
                None => format!("{} LBAs (LBA size unknown)", ns.nsze),
            },
        );
        line(
            &mut o,
            "  Capacity / used",
            format!("{} / {} LBAs", ns.ncap, ns.nuse),
        );
        if let Some(f) = ns.active_format {
            line(
                &mut o,
                "  LBA format",
                format!(
                    "#{} of {}: {} B data, {} B metadata",
                    ns.active_format_index,
                    ns.lba_format_count,
                    f.lba_size.map_or("?".to_string(), |s| s.to_string()),
                    f.metadata_size
                ),
            );
        }
        if let Some(e) = ns.eui64 {
            line(&mut o, "  EUI-64", format!("{e:016x}"));
        }
        if let Some(g) = ns.nguid {
            line(&mut o, "  NGUID", format!("{g:032x}"));
        }
        list(&mut o, "  Namespace anomalies", &ns.anomalies);
    }
    guess(&mut o, &r.controller_guess);
    errors(&mut o, &r.errors);
    o
}

fn ata_logs(r: &AtaLogs) -> String {
    let mut o = String::new();
    line(&mut o, "Model", &r.model);
    line(&mut o, "Serial", &r.serial);
    line(&mut o, "Firmware", &r.firmware);
    if let Some(s) = &r.smart {
        let _ = writeln!(
            o,
            "\nSMART data (attribute table revision {}; checksum {}):",
            s.revision,
            if s.checksum.is_valid() {
                "valid"
            } else {
                "INVALID"
            }
        );
        let _ = writeln!(
            o,
            "  Raw values and most attribute meanings are vendor specific; names are\n  \
             conventional, not guaranteed for this drive. No thresholds are read."
        );
        let _ = writeln!(
            o,
            "  {:>3}  {:<5} {:<4} {:>5} {:>5}  {:<16} meaning",
            "ID", "flags", "type", "value", "worst", "raw"
        );
        for a in &s.attributes {
            let _ = writeln!(
                o,
                "  {:>3}  {:04x}  {:<4} {:>5} {:>5}  {:<16} {}",
                a.id,
                a.flags,
                if a.prefailure { "pre" } else { "age" },
                a.value,
                a.worst,
                a.raw,
                a.conventional_name.unwrap_or("vendor specific")
            );
        }
        line(
            &mut o,
            "Self-test status",
            format!("{} ({:x}h)", s.self_test_status_text, s.self_test_status),
        );
    }
    if let Some(l) = &r.self_test_log {
        let _ = writeln!(o, "\nSMART self-test log (newest first):");
        if l.entries.is_empty() {
            let _ = writeln!(o, "  (empty)");
        }
        for e in &l.entries {
            let _ = writeln!(
                o,
                "  {:<24} {:<40} at {:>6} h{}",
                e.test_name,
                e.status_text,
                e.lifetime_hours,
                if (3..=8).contains(&e.status) {
                    format!(", failing LBA {}", e.failing_lba)
                } else {
                    String::new()
                }
            );
        }
    }
    if let Some(d) = &r.log_directory {
        let _ = writeln!(o, "\nGP log directory (version {}):", d.version);
        for e in &d.logs {
            let _ = writeln!(o, "  {:02X}h  {:>5} pages  {}", e.address, e.pages, e.name);
        }
    }
    for p in &r.device_statistics {
        let _ = writeln!(o, "\nDevice statistics page {:02X}h ({}):", p.page, p.name);
        for s in &p.statistics {
            let name = s
                .name
                .map_or_else(|| format!("offset {}", s.offset), str::to_string);
            let value = if !s.valid {
                "(not valid)".to_string()
            } else if let Some(c) = s.celsius {
                celsius_text(c)
            } else {
                s.value.to_string()
            };
            let _ = writeln!(
                o,
                "  {name:<52} {value}{}",
                if s.monitored_condition_met {
                    "  [monitored condition met]"
                } else {
                    ""
                }
            );
        }
    }
    o.push('\n');
    list(&mut o, "Notes", &r.notes);
    errors(&mut o, &r.errors);
    o
}

fn nvme_logs(r: &NvmeLogs) -> String {
    let mut o = String::new();
    line(&mut o, "Model", &r.model);
    line(&mut o, "Serial", &r.serial);
    line(&mut o, "Firmware", &r.firmware);
    if let Some(s) = &r.smart_health {
        let _ = writeln!(o, "\nSMART / Health information:");
        line(
            &mut o,
            "  Critical warning",
            if s.critical_warnings.is_empty() {
                format!("{:02x}h (none)", s.critical_warning)
            } else {
                format!(
                    "{:02x}h: {}",
                    s.critical_warning,
                    s.critical_warnings.join("; ")
                )
            },
        );
        line(
            &mut o,
            "  Temperature",
            s.temperature_celsius()
                .map_or("not reported".to_string(), |c| format!("{c} C")),
        );
        line(
            &mut o,
            "  Available spare",
            format!(
                "{}% (threshold {}%)",
                s.available_spare_percent, s.available_spare_threshold_percent
            ),
        );
        line(
            &mut o,
            "  Percentage used",
            format!("{}%", s.percentage_used),
        );
        line(
            &mut o,
            "  Data read",
            format!(
                "{} ({} units)",
                human_bytes(s.bytes_read()),
                s.data_units_read
            ),
        );
        line(
            &mut o,
            "  Data written",
            format!(
                "{} ({} units)",
                human_bytes(s.bytes_written()),
                s.data_units_written
            ),
        );
        line(&mut o, "  Power cycles", s.power_cycles);
        line(&mut o, "  Power-on hours", s.power_on_hours);
        line(&mut o, "  Unsafe shutdowns", s.unsafe_shutdowns);
        line(&mut o, "  Media errors", s.media_errors);
        line(&mut o, "  Error log entries", s.error_log_entries);
        for (n, k) in &s.temperature_sensors_kelvin {
            line(
                &mut o,
                &format!("  Temperature sensor {n}"),
                format!("{} C", i32::from(*k) - 273),
            );
        }
    }
    if let Some(entries) = &r.error_log {
        let _ = writeln!(o, "\nError information log ({} entries):", entries.len());
        for e in entries {
            let _ = writeln!(
                o,
                "  #{:<6} SQ {:<3} CID {:04x}  SCT {} SC {:02x}h{}  LBA {}  NSID {}",
                e.error_count,
                e.sqid,
                e.cid,
                e.status_code_type,
                e.status_code,
                if e.do_not_retry { " DNR" } else { "" },
                e.lba,
                e.nsid
            );
        }
    }
    if let Some(f) = &r.firmware_slots {
        let _ = writeln!(
            o,
            "\nFirmware slots (active: {}, next reset: {}):",
            f.active_slot,
            f.next_reset_slot
                .map_or("not set".to_string(), |s| s.to_string())
        );
        for s in &f.slots {
            let _ = writeln!(o, "  slot {}: {}", s.slot, s.revision);
        }
    }
    o.push('\n');
    list(&mut o, "Notes", &r.notes);
    errors(&mut o, &r.errors);
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Interface, Op};
    use crate::collect::execute;
    use crate::collect::tests::{ata_identify_data, nvme_ctrl_data};
    use drivesalvage_transport::mock::{MockReply, MockTransport};
    use drivesalvage_transport::{AtaCommand, NvmeAdminCommand};

    #[test]
    fn implausible_temperatures_are_flagged() {
        assert_eq!(celsius_text(40), "40 C");
        assert_eq!(celsius_text(-5), "-5 C");
        assert_eq!(
            celsius_text(-97),
            "-97 C (implausible; the drive marks it valid)"
        );
        assert!(celsius_text(-128).contains("implausible"));
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1_000_204_886_016), "1.00 TB");
        assert_eq!(human_bytes(6_001_175_126_016), "6.00 TB");
        assert_eq!(human_bytes(u128::MAX).split(' ').nth(1), Some("EB"));
    }

    #[test]
    fn ata_identify_text_labels_guess() {
        let mut t = MockTransport::new().on_ata(
            AtaCommand::identify_device(),
            MockReply::Data(ata_identify_data(true)),
        );
        let r = execute(&mut t, Op::Identify, Interface::Ata, None).unwrap();
        let s = render(&r);
        assert!(s.contains("Samsung SSD 870 EVO 1TB"));
        assert!(s.contains("Controller (GUESS)"));
        assert!(s.contains("confidence: medium"));
        assert!(s.contains("solid state"));
    }

    #[test]
    fn nvme_identify_text() {
        let mut t = MockTransport::new().on_nvme(
            NvmeAdminCommand::identify(1, 0),
            MockReply::Data(nvme_ctrl_data()),
        );
        let r = execute(&mut t, Op::Identify, Interface::Nvme, None).unwrap();
        let s = render(&r);
        assert!(s.contains("144d (Samsung Electronics)"));
        assert!(s.contains("00-25-38"));
        assert!(s.contains("Controller (GUESS)"));
        // Namespace 1 had no canned reply.
        assert!(s.contains("Failed steps:"));
    }
}
