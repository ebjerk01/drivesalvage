// SPDX-License-Identifier: GPL-3.0-or-later
//! LOG SENSE pages and the READ DEFECT DATA header.
//!
//! Provenance: SPC-4 (T10/BSR INCITS 513 r37a) 7.3.1 log page structure (byte
//! 0 DS (7), SPF (6), PAGE CODE (5-0); byte 1 SUBPAGE CODE; bytes 2-3 PAGE
//! LENGTH) and log parameter structure (bytes 0-1 PARAMETER CODE, byte 2
//! control bits with FORMAT AND LINKING (1-0), byte 3 PARAMETER LENGTH);
//! 7.3.2 error counter pages (02h write, 03h read, 05h verify; parameter
//! codes 0000h-0006h, Table 357); 7.3.9 Non-Medium Error (06h); 7.3.21
//! Temperature (0Dh, Table 432: 0000h temperature, 0001h reference
//! temperature, byte 5 in degrees Celsius, FFh not available); 7.3.20
//! Start-Stop Cycle Counter (0Eh: 0001h date of manufacture, 0002h accounting
//! date, 0003h-0006h specified/accumulated start-stop and load-unload
//! cycles); 7.3.18 Self-Test Results (10h, Table 422: twenty 14h-byte
//! parameters 0001h-0014h with SELF-TEST CODE (7-5) and SELF-TEST RESULTS
//! (3-0) in byte 4, SELF-TEST NUMBER, ACCUMULATED POWER ON HOURS, ADDRESS OF
//! FIRST FAILURE and sense key/ASC/ASCQ, results per Table 424); 7.3.8
//! Informational Exceptions (2Fh: 0000h with INFORMATIONAL EXCEPTION ASC,
//! ASCQ and MOST RECENT TEMPERATURE READING); SBC-3 (r35) 6.4.10 Solid State
//! Media (11h: 0001h PERCENTAGE USED ENDURANCE INDICATOR) and 6.4.2
//! Background Scan Results (15h: status parameter 0000h, Table 179 BACKGROUND
//! SCAN STATUS; medium scan parameters 0001h-0800h with REASSIGN STATUS,
//! sense key/ASC/ASCQ and the LBA); SBC-3 5.13/5.14 READ DEFECT DATA (10)
//! and (12) parameter headers (PLISTV, GLISTV, DEFECT LIST FORMAT, DEFECT LIST
//! LENGTH) with the descriptor sizes of 6.1 (short block 4 bytes, the other
//! formats 8); SSC-3 (T10/1611-D r05) 8.2.3 TapeAlert (2Eh: parameters
//! 0001h-0040h of one flag byte) and 8.2.4 TapeAlert Response (12h), with
//! the flag names of the TapeAlert specification (T10/02-142r0, public).

use serde::Serialize;

use super::{asc_text, be, be16, be32, be64, sense_key_name};
use crate::parse::{need, ParseError};

/// Log pages this suite decodes.
pub mod page {
    pub const SUPPORTED: u8 = 0x00;
    pub const WRITE_ERRORS: u8 = 0x02;
    pub const READ_ERRORS: u8 = 0x03;
    pub const VERIFY_ERRORS: u8 = 0x05;
    pub const NON_MEDIUM: u8 = 0x06;
    pub const SEQUENTIAL_ACCESS: u8 = 0x0c;
    pub const TEMPERATURE: u8 = 0x0d;
    pub const START_STOP: u8 = 0x0e;
    pub const SELF_TEST: u8 = 0x10;
    pub const SOLID_STATE: u8 = 0x11;
    pub const TAPEALERT_RESPONSE: u8 = 0x12;
    pub const BACKGROUND_SCAN: u8 = 0x15;
    pub const TAPEALERT: u8 = 0x2e;
    pub const INFO_EXCEPTIONS: u8 = 0x2f;
}

/// Name of a log page (SPC-4 Table 349, SBC-3 Table 168, SSC-3 Table 70).
pub fn page_name(p: u8) -> &'static str {
    match p {
        0x00 => "supported log pages",
        0x02 => "write error counters",
        0x03 => "read error counters",
        0x04 => "read reverse error counters",
        0x05 => "verify error counters",
        0x06 => "non-medium errors",
        0x07 => "last n error events",
        0x08 => "format status",
        0x0b => "last n deferred errors",
        0x0c => "sequential access device / logical block provisioning",
        0x0d => "temperature",
        0x0e => "start-stop cycle counter",
        0x0f => "application client",
        0x10 => "self-test results",
        0x11 => "solid state media / DT device status",
        0x12 => "TapeAlert response",
        0x13 => "requested recovery",
        0x14 => "device statistics",
        0x15 => "background scan results",
        0x16 => "ATA PASS-THROUGH results / service buffers",
        0x17 => "volume statistics / non-volatile cache",
        0x18 => "protocol specific port",
        0x19 => "general statistics and performance",
        0x1a => "power condition transitions",
        0x2e => "TapeAlert",
        0x2f => "informational exceptions",
        0x30..=0x3e => "vendor specific",
        _ => "other",
    }
}

/// One log parameter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogParam {
    pub code: u16,
    /// Control byte (DU, TSD, ETC, TMC, FORMAT AND LINKING).
    pub control: u8,
    #[serde(skip)]
    pub value: Vec<u8>,
}

impl LogParam {
    /// The value as an unsigned big-endian counter (up to 8 bytes; longer
    /// values keep their last 8).
    pub fn counter(&self) -> u64 {
        let v = &self.value;
        let s = &v[v.len().saturating_sub(8)..];
        be(s, 0, s.len())
    }
}

/// A log page split into its parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogPage {
    pub page: u8,
    pub subpage: u8,
    pub params: Vec<LogParam>,
}

impl LogPage {
    /// Parses a log page and checks its page code. Parameters that run past
    /// PAGE LENGTH or the buffer are dropped.
    pub fn parse(b: &[u8], expect: u8) -> Result<LogPage, ParseError> {
        need("log page", b, 4)?;
        let page = b[0] & 0x3f;
        if page != expect {
            return Err(ParseError::Invalid {
                what: "log page",
                detail: format!("page code {page:02x}h, expected {expect:02x}h"),
            });
        }
        let end = (4 + usize::from(be16(b, 2))).min(b.len());
        let mut params = Vec::new();
        let mut o = 4;
        while o + 4 <= end {
            let len = usize::from(b[o + 3]);
            let Some(v) = b.get(o + 4..o + 4 + len).filter(|_| o + 4 + len <= end) else {
                break;
            };
            params.push(LogParam {
                code: be16(b, o),
                control: b[o + 2],
                value: v.to_vec(),
            });
            o += 4 + len;
        }
        Ok(LogPage {
            page,
            subpage: b[1],
            params,
        })
    }

    pub fn param(&self, code: u16) -> Option<&LogParam> {
        self.params.iter().find(|p| p.code == code)
    }

    pub fn counter(&self, code: u16) -> Option<u64> {
        self.param(code).map(LogParam::counter)
    }
}

/// Supported Log Pages (00h): the page codes (subpage 0).
pub fn supported_pages(b: &[u8]) -> Result<Vec<u8>, ParseError> {
    need("supported log pages", b, 4)?;
    if b[0] & 0x3f != 0 {
        return Err(ParseError::Invalid {
            what: "supported log pages",
            detail: format!("page code {:02x}h", b[0] & 0x3f),
        });
    }
    let end = (4 + usize::from(be16(b, 2))).min(b.len());
    Ok(b[4..end].iter().map(|p| p & 0x3f).collect())
}

/// An error counter page (02h, 03h, 05h).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ErrorCounters {
    pub corrected_without_delay: Option<u64>,
    pub corrected_with_delay: Option<u64>,
    pub total_rewrites_or_rereads: Option<u64>,
    pub total_corrected: Option<u64>,
    pub correction_algorithm_runs: Option<u64>,
    pub bytes_processed: Option<u64>,
    pub total_uncorrected: Option<u64>,
}

impl ErrorCounters {
    pub fn parse(b: &[u8], page: u8) -> Result<ErrorCounters, ParseError> {
        let p = LogPage::parse(b, page)?;
        Ok(ErrorCounters {
            corrected_without_delay: p.counter(0),
            corrected_with_delay: p.counter(1),
            total_rewrites_or_rereads: p.counter(2),
            total_corrected: p.counter(3),
            correction_algorithm_runs: p.counter(4),
            bytes_processed: p.counter(5),
            total_uncorrected: p.counter(6),
        })
    }
}

/// Non-Medium Error count (06h).
pub fn non_medium_errors(b: &[u8]) -> Result<Option<u64>, ParseError> {
    Ok(LogPage::parse(b, page::NON_MEDIUM)?.counter(0))
}

/// Temperature (0Dh).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Temperature {
    pub current_c: Option<u8>,
    pub reference_c: Option<u8>,
}

impl Temperature {
    pub fn parse(b: &[u8]) -> Result<Temperature, ParseError> {
        let p = LogPage::parse(b, page::TEMPERATURE)?;
        let t = |code| {
            p.param(code)
                .and_then(|x| x.value.get(1).copied())
                .filter(|&c| c != 0xff)
        };
        Ok(Temperature {
            current_c: t(0),
            reference_c: t(1),
        })
    }
}

/// Start-Stop Cycle Counter (0Eh).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StartStop {
    /// "YYYY week WW".
    pub manufactured: Option<String>,
    pub accounting_date: Option<String>,
    pub specified_start_stop_cycles: Option<u64>,
    pub start_stop_cycles: Option<u64>,
    pub specified_load_unload_cycles: Option<u64>,
    pub load_unload_cycles: Option<u64>,
}

fn year_week(v: &[u8]) -> Option<String> {
    if v.len() < 6 || v.iter().all(|&c| c == b' ' || c == 0) {
        return None;
    }
    let s = |r: std::ops::Range<usize>| super::ascii(v, r.start, r.len());
    Some(format!("{} week {}", s(0..4), s(4..6)))
}

impl StartStop {
    pub fn parse(b: &[u8]) -> Result<StartStop, ParseError> {
        let p = LogPage::parse(b, page::START_STOP)?;
        Ok(StartStop {
            manufactured: p.param(1).and_then(|x| year_week(&x.value)),
            accounting_date: p.param(2).and_then(|x| year_week(&x.value)),
            specified_start_stop_cycles: p.counter(3),
            start_stop_cycles: p.counter(4),
            specified_load_unload_cycles: p.counter(5),
            load_unload_cycles: p.counter(6),
        })
    }
}

/// One entry of the Self-Test Results page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelfTest {
    pub number: u8,
    /// SELF-TEST CODE: 1 background short, 2 background extended, 5
    /// foreground short, 6 foreground extended.
    pub code: u8,
    pub kind: &'static str,
    pub result: u8,
    pub result_text: &'static str,
    pub power_on_hours: u16,
    /// ADDRESS OF FIRST FAILURE (all ones: none).
    pub first_failure_lba: Option<u64>,
    pub sense: Option<String>,
}

impl SelfTest {
    /// The test failed (results 3-7).
    pub fn failed(&self) -> bool {
        (3..=7).contains(&self.result)
    }
}

fn self_test_kind(c: u8) -> &'static str {
    match c {
        0 => "default",
        1 => "background short",
        2 => "background extended",
        4 => "abort background",
        5 => "foreground short",
        6 => "foreground extended",
        _ => "reserved",
    }
}

fn self_test_result(r: u8) -> &'static str {
    match r {
        0 => "completed without error",
        1 => "aborted by SEND DIAGNOSTIC",
        2 => "aborted by another method",
        3 => "failed: unknown error",
        4 => "failed: segment unknown",
        5 => "failed: first segment",
        6 => "failed: second segment",
        7 => "failed: another segment",
        0xf => "in progress",
        _ => "reserved",
    }
}

fn sense_text(key: u8, asc: u8, ascq: u8) -> String {
    let mut s = format!("{} {asc:02x}h/{ascq:02x}h", sense_key_name(key));
    if let Some(t) = asc_text(asc, ascq) {
        s.push_str(": ");
        s.push_str(t);
    }
    s
}

/// Self-Test Results (10h), most recent first; unused entries are dropped.
pub fn self_tests(b: &[u8]) -> Result<Vec<SelfTest>, ParseError> {
    let p = LogPage::parse(b, page::SELF_TEST)?;
    let mut out = Vec::new();
    for x in &p.params {
        let v = &x.value;
        if !(1..=0x14).contains(&x.code) || v.len() < 0x10 || v.iter().all(|&c| c == 0) {
            continue;
        }
        let code = v[0] >> 5;
        let result = v[0] & 0x0f;
        let lba = be64(v, 4);
        let (key, asc, ascq) = (v[12] & 0x0f, v[13], v[14]);
        out.push(SelfTest {
            number: v[1],
            code,
            kind: self_test_kind(code),
            result,
            result_text: self_test_result(result),
            power_on_hours: be16(v, 2),
            first_failure_lba: (lba != u64::MAX && (3..=7).contains(&result)).then_some(lba),
            sense: (key != 0 || asc != 0).then(|| sense_text(key, asc, ascq)),
        });
    }
    Ok(out)
}

/// Percentage Used Endurance Indicator of the Solid State Media page (11h).
pub fn endurance_used(b: &[u8]) -> Result<Option<u8>, ParseError> {
    let p = LogPage::parse(b, page::SOLID_STATE)?;
    Ok(p.param(1).and_then(|x| x.value.get(3).copied()))
}

/// Background Scan Results (15h).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BackgroundScan {
    pub power_on_minutes: Option<u32>,
    pub status: Option<u8>,
    pub status_text: Option<&'static str>,
    pub scans_performed: Option<u16>,
    /// Progress of the current scan, percent.
    pub progress_percent: Option<f64>,
    pub medium_scans_performed: Option<u16>,
    /// Medium errors the scans found.
    pub defects: Vec<ScanDefect>,
}

/// One Background Scan medium scan parameter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanDefect {
    pub power_on_minutes: u32,
    pub reassign_status: u8,
    pub reassign_text: &'static str,
    pub sense: String,
    pub lba: u64,
}

impl BackgroundScan {
    pub fn parse(b: &[u8]) -> Result<BackgroundScan, ParseError> {
        let p = LogPage::parse(b, page::BACKGROUND_SCAN)?;
        let mut r = BackgroundScan::default();
        if let Some(s) = p.param(0).filter(|s| s.value.len() >= 12) {
            let v = &s.value;
            r.power_on_minutes = Some(be32(v, 0));
            r.status = Some(v[5]);
            r.status_text = Some(match v[5] {
                0 => "no scans active",
                1 => "background medium scan active",
                2 => "background pre-scan active",
                3 => "halted: fatal error",
                4 => "halted: vendor-specific pattern of errors",
                5 => "halted: medium formatted without P-list",
                6 => "halted: vendor-specific cause",
                7 => "halted: temperature out of range",
                8 => "waiting for the scan interval timer",
                9 => "halted: waiting for the host",
                0xa => "halted: suspended by the host",
                _ => "reserved",
            });
            r.scans_performed = Some(be16(v, 6));
            r.progress_percent = Some(f64::from(be16(v, 8)) * 100.0 / 65536.0);
            r.medium_scans_performed = Some(be16(v, 10));
        }
        for x in p.params.iter().filter(|x| (1..=0x800).contains(&x.code)) {
            let v = &x.value;
            if v.len() < 20 {
                continue;
            }
            let rs = v[4] >> 4;
            r.defects.push(ScanDefect {
                power_on_minutes: be32(v, 0),
                reassign_status: rs,
                reassign_text: match rs {
                    1 => "not reassigned, needs a write or REASSIGN BLOCKS",
                    2 => "reassigned by the device (recovered)",
                    4 => "reassignment failed",
                    5 => "recovered by rewriting in place",
                    6 => "reassigned by the application client",
                    7 => "reassignment by the application client failed",
                    _ => "reserved",
                },
                sense: sense_text(v[4] & 0x0f, v[5], v[6]),
                lba: be64(v, 12),
            });
        }
        Ok(r)
    }
}

/// Informational Exceptions (2Fh) general parameter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct InfoExceptions {
    pub asc: u8,
    pub ascq: u8,
    /// What the ASC says; "no exception" for 00h.
    pub text: String,
    pub temperature_c: Option<u8>,
    /// ASC 5Dh: the device predicts its own failure.
    pub failure_predicted: bool,
}

impl InfoExceptions {
    pub fn parse(b: &[u8]) -> Result<Option<InfoExceptions>, ParseError> {
        let p = LogPage::parse(b, page::INFO_EXCEPTIONS)?;
        Ok(p.param(0).filter(|x| x.value.len() >= 2).map(|x| {
            let (asc, ascq) = (x.value[0], x.value[1]);
            InfoExceptions {
                asc,
                ascq,
                text: if asc == 0 {
                    "no exception".into()
                } else {
                    asc_text(asc, ascq)
                        .map_or_else(|| format!("ASC/ASCQ {asc:02x}h/{ascq:02x}h"), str::to_owned)
                },
                temperature_c: x.value.get(2).copied().filter(|&t| t != 0 && t != 0xff),
                failure_predicted: asc == 0x5d && ascq != 0xff,
            }
        }))
    }
}

/// A TapeAlert flag that is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TapeAlertFlag {
    pub flag: u16,
    pub name: &'static str,
    /// "critical", "warning" or "information".
    pub severity: &'static str,
}

/// TapeAlert flag names and severities (TapeAlert specification, flags
/// 01h-40h; the classification follows its table).
pub fn tapealert_flag(n: u16) -> (&'static str, &'static str) {
    let (c, w, i) = ("critical", "warning", "information");
    match n {
        0x01 => ("read warning", w),
        0x02 => ("write warning", w),
        0x03 => ("hard error", w),
        0x04 => ("media", c),
        0x05 => ("read failure", c),
        0x06 => ("write failure", c),
        0x07 => ("media life", w),
        0x08 => ("not data grade", w),
        0x09 => ("write protect", c),
        0x0a => ("no removal", i),
        0x0b => ("cleaning media", i),
        0x0c => ("unsupported format", i),
        0x0d => ("recoverable mechanical cartridge failure", c),
        0x0e => ("unrecoverable mechanical cartridge failure", c),
        0x0f => ("memory chip in cartridge failure", w),
        0x10 => ("forced eject", c),
        0x11 => ("read only format", w),
        0x12 => ("tape directory corrupted on load", w),
        0x13 => ("nearing media life", i),
        0x14 => ("clean now", c),
        0x15 => ("clean periodic", w),
        0x16 => ("expired cleaning media", c),
        0x17 => ("invalid cleaning tape", c),
        0x18 => ("retension requested", w),
        0x19 => ("dual-port interface error", w),
        0x1a => ("cooling fan failure", w),
        0x1b => ("power supply failure", w),
        0x1c => ("power consumption", w),
        0x1d => ("drive maintenance", w),
        0x1e => ("hardware A", c),
        0x1f => ("hardware B", c),
        0x20 => ("interface", w),
        0x21 => ("eject media", c),
        0x22 => ("download fail", w),
        0x23 => ("drive humidity", w),
        0x24 => ("drive temperature", w),
        0x25 => ("drive voltage", w),
        0x26 => ("predictive failure", c),
        0x27 => ("diagnostics required", w),
        0x28..=0x2e => ("obsolete (autoloader)", i),
        0x2f..=0x31 => ("reserved", i),
        0x32 => ("lost statistics", w),
        0x33 => ("tape directory invalid at unload", w),
        0x34 => ("tape system area write failure", c),
        0x35 => ("tape system area read failure", c),
        0x36 => ("no start of data", c),
        0x37 => ("loading failure", c),
        0x38 => ("unrecoverable unload failure", c),
        0x39 => ("automation interface failure", c),
        0x3a => ("firmware failure", w),
        0x3b => ("WORM medium integrity check failed", w),
        0x3c => ("WORM medium overwrite attempted", w),
        _ => ("reserved", i),
    }
}

/// The set flags of a TapeAlert (2Eh) or TapeAlert Response (12h) page.
/// Page 2Eh has one parameter per flag; page 12h one 8-byte bitmap
/// (parameter 0000h, flag 1 in the most significant bit).
pub fn tapealert(b: &[u8]) -> Result<Vec<TapeAlertFlag>, ParseError> {
    need("TapeAlert page", b, 4)?;
    let page_code = b[0] & 0x3f;
    let p = LogPage::parse(b, page_code)?;
    let mut set = Vec::new();
    match page_code {
        page::TAPEALERT => {
            for x in &p.params {
                if (1..=0x40).contains(&x.code) && x.value.first().is_some_and(|v| v & 1 != 0) {
                    set.push(x.code);
                }
            }
        }
        page::TAPEALERT_RESPONSE => {
            if let Some(x) = p.param(0) {
                let bits = be64(&x.value, 0);
                for f in 1..=64u16 {
                    if x.value.len() >= 8 && bits & (1u64 << (64 - f)) != 0 {
                        set.push(f);
                    }
                }
            }
        }
        other => {
            return Err(ParseError::Invalid {
                what: "TapeAlert page",
                detail: format!("page code {other:02x}h"),
            })
        }
    }
    Ok(set
        .into_iter()
        .map(|flag| {
            let (name, severity) = tapealert_flag(flag);
            TapeAlertFlag {
                flag,
                name,
                severity,
            }
        })
        .collect())
}

/// The header of READ DEFECT DATA (10) or (12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DefectHeader {
    pub plist_valid: bool,
    pub glist_valid: bool,
    /// DEFECT LIST FORMAT the device answered with.
    pub format: u8,
    pub list_bytes: u32,
    /// Number of descriptors (list bytes / descriptor size); `None` for the
    /// vendor-specific format.
    pub count: Option<u32>,
}

impl DefectHeader {
    /// `twelve`: the 8-byte header of READ DEFECT DATA (12), else the 4-byte
    /// header of (10).
    pub fn parse(b: &[u8], twelve: bool) -> Result<DefectHeader, ParseError> {
        need("defect list header", b, if twelve { 8 } else { 4 })?;
        let format = b[1] & 0x07;
        let list_bytes = if twelve {
            be32(b, 4)
        } else {
            u32::from(be16(b, 2))
        };
        let per = match format {
            0 => Some(4),
            3..=5 => Some(8),
            _ => None,
        };
        Ok(DefectHeader {
            plist_valid: b[1] & 0x10 != 0,
            glist_valid: b[1] & 0x08 != 0,
            format,
            list_bytes,
            count: per.map(|p| list_bytes / p),
        })
    }
}

/// Builds a log page from `(code, value)` parameters (binary format), for
/// simulated devices and tests.
pub fn build(page_code: u8, params: &[(u16, &[u8])]) -> Vec<u8> {
    let mut b = vec![page_code & 0x3f, 0, 0, 0];
    for (code, v) in params {
        b.extend_from_slice(&code.to_be_bytes());
        b.push(0x03);
        b.push(v.len() as u8);
        b.extend_from_slice(v);
    }
    let len = (b.len() - 4) as u16;
    b[2..4].copy_from_slice(&len.to_be_bytes());
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::fuzz;

    fn self_test_page() -> Vec<u8> {
        let mut ok = [0u8; 16];
        ok[0] = 0x40; // background extended, completed
        ok[1] = 2;
        ok[2..4].copy_from_slice(&1000u16.to_be_bytes());
        ok[4..12].fill(0xff);
        let mut bad = [0u8; 16];
        bad[0] = 0x47; // background extended, failed in another segment
        bad[1] = 1;
        bad[4..12].copy_from_slice(&123_456u64.to_be_bytes());
        bad[12] = 3;
        bad[13] = 0x11;
        build(0x10, &[(1, &ok), (2, &bad), (3, &[0u8; 16])])
    }

    #[test]
    fn generic_and_counters() {
        let sup = vec![0, 0, 0, 4, 0, 2, 3, 0x2f];
        assert_eq!(supported_pages(&sup).unwrap(), vec![0, 2, 3, 0x2f]);
        let rd = build(
            3,
            &[
                (0, &[0, 5]),
                (3, &[0, 0, 0, 7]),
                (5, &[1, 0, 0, 0, 0]),
                (6, &[2]),
            ],
        );
        let c = ErrorCounters::parse(&rd, 3).unwrap();
        assert_eq!(c.corrected_without_delay, Some(5));
        assert_eq!(c.total_corrected, Some(7));
        assert_eq!(c.bytes_processed, Some(1 << 32));
        assert_eq!(c.total_uncorrected, Some(2));
        assert_eq!(c.corrected_with_delay, None);
        assert!(ErrorCounters::parse(&rd, 2).is_err(), "page code checked");
        assert_eq!(
            non_medium_errors(&build(6, &[(0, &[0, 0, 0, 9])])).unwrap(),
            Some(9)
        );
        let t = Temperature::parse(&build(0x0d, &[(0, &[0, 38]), (1, &[0, 0xff])])).unwrap();
        assert_eq!((t.current_c, t.reference_c), (Some(38), None));
        let s = StartStop::parse(&build(
            0x0e,
            &[
                (1, b"200912"),
                (3, &[0, 0, 0xc3, 0x50]),
                (4, &[0, 0, 0, 42]),
            ],
        ))
        .unwrap();
        assert_eq!(s.manufactured.as_deref(), Some("2009 week 12"));
        assert_eq!(s.specified_start_stop_cycles, Some(50_000));
        assert_eq!(s.start_stop_cycles, Some(42));
        assert_eq!(
            endurance_used(&build(0x11, &[(1, &[0, 0, 0, 17])])).unwrap(),
            Some(17)
        );
    }

    #[test]
    fn self_test_results() {
        let t = self_tests(&self_test_page()).unwrap();
        assert_eq!(t.len(), 2, "the all-zero entry is unused");
        assert_eq!(t[0].kind, "background extended");
        assert!(!t[0].failed());
        assert_eq!(t[0].first_failure_lba, None);
        assert!(t[1].failed());
        assert_eq!(t[1].first_failure_lba, Some(123_456));
        assert!(t[1]
            .sense
            .as_deref()
            .unwrap()
            .contains("unrecovered read error"));
    }

    #[test]
    fn background_scan_and_exceptions() {
        let mut st = [0u8; 12];
        st[0..4].copy_from_slice(&600u32.to_be_bytes());
        st[5] = 8;
        st[6..8].copy_from_slice(&3u16.to_be_bytes());
        st[8..10].copy_from_slice(&0x8000u16.to_be_bytes());
        let mut d = [0u8; 20];
        d[4] = 0x13;
        d[5] = 0x11;
        d[12..20].copy_from_slice(&777u64.to_be_bytes());
        let b = BackgroundScan::parse(&build(0x15, &[(0, &st), (1, &d)])).unwrap();
        assert_eq!(b.scans_performed, Some(3));
        assert_eq!(b.progress_percent, Some(50.0));
        assert_eq!(b.defects.len(), 1);
        assert_eq!(b.defects[0].lba, 777);
        assert_eq!(b.defects[0].reassign_status, 1);
        let ie = InfoExceptions::parse(&build(0x2f, &[(0, &[0x5d, 0x10, 40])]))
            .unwrap()
            .unwrap();
        assert!(ie.failure_predicted);
        assert_eq!(ie.temperature_c, Some(40));
        let ok = InfoExceptions::parse(&build(0x2f, &[(0, &[0, 0, 30])]))
            .unwrap()
            .unwrap();
        assert!(!ok.failure_predicted);
        assert_eq!(ok.text, "no exception");
    }

    #[test]
    fn tapealert_pages() {
        let p = build(0x2e, &[(3, &[1]), (4, &[0]), (0x14, &[1])]);
        let f = tapealert(&p).unwrap();
        assert_eq!(f.iter().map(|x| x.flag).collect::<Vec<_>>(), vec![3, 0x14]);
        assert_eq!(f[1].name, "clean now");
        assert_eq!(f[1].severity, "critical");
        let bits: u64 = (1 << 63) | (1 << (64 - 0x14));
        let r = tapealert(&build(0x12, &[(0, &bits.to_be_bytes())])).unwrap();
        assert_eq!(r.iter().map(|x| x.flag).collect::<Vec<_>>(), vec![1, 0x14]);
        assert!(tapealert(&build(0x2f, &[])).is_err());
    }

    #[test]
    fn defect_headers() {
        let h = DefectHeader::parse(&[0, 0x0c, 0, 40], false).unwrap();
        assert!(h.glist_valid && !h.plist_valid);
        assert_eq!(h.count, Some(5));
        let h = DefectHeader::parse(&[0, 0x08, 0, 0, 0, 0, 0, 16], true).unwrap();
        assert_eq!((h.format, h.count), (0, Some(4)));
        assert_eq!(
            DefectHeader::parse(&[0, 0x0e, 0, 8], false).unwrap().count,
            None
        );
        assert!(DefectHeader::parse(&[0, 0, 0], false).is_err());
    }

    #[test]
    fn survives_fuzzing() {
        let mut all = |x: &[u8]| {
            let _ = supported_pages(x);
            for p in [2, 3, 5] {
                let _ = ErrorCounters::parse(x, p);
            }
            let _ = non_medium_errors(x);
            let _ = Temperature::parse(x);
            let _ = StartStop::parse(x);
            let _ = self_tests(x);
            let _ = endurance_used(x);
            let _ = BackgroundScan::parse(x);
            let _ = InfoExceptions::parse(x);
            let _ = tapealert(x);
            let _ = DefectHeader::parse(x, false);
            let _ = DefectHeader::parse(x, true);
        };
        fuzz::run(&self_test_page(), 300, &mut all);
        fuzz::run(
            &build(0x15, &[(0, &[0u8; 12]), (1, &[0u8; 20])]),
            200,
            &mut all,
        );
        fuzz::run(&build(0x12, &[(0, &[0xff; 8])]), 100, &mut all);
    }
}
