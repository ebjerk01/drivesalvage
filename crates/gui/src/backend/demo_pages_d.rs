// SPDX-License-Identifier: GPL-3.0-or-later
//! The "Data tapes & archives" page with made-up data, for screenshots and
//! tests: a made-up tape drive and tapes, made-up archives (a tar with a
//! damaged stretch, an NTBackup `.bkf` with an encrypted set that spans two
//! files). No device is opened and nothing is written.
//!
//! Provenance: original code and made-up data.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage_appcore::archives::{
    DataSet, ExtractReport, ExtractRequest, Extracted, Kind, Medium, Member, MtfInfo, Opened,
    Report, Source, Status, Summary, What, Written,
};
use drivesalvage_appcore::datatape::{
    motion_name, Alert, Drive, DriveView, Motion, ReadOptions, ReadOutcome, ReadProgress,
    TapeEvent, TapeFile,
};

use super::demo::DemoBackend;
use super::pages_d::{JobEvent, PagesD};

/// Where the made-up tape reads go.
pub const DEMO_TAPES: &str = "/home/user/Tapes";
/// The made-up NTBackup file.
pub const DEMO_BKF: &str = "/home/user/Backups/server-2009.bkf";
/// The made-up tar.
pub const DEMO_TAR: &str = "/home/user/Tapes/tape-2026-12-01/file-0000.bin";

pub fn demo_drive() -> Drive {
    Drive {
        node: PathBuf::from("/dev/nst0"),
        sg: Some(PathBuf::from("/dev/sg3")),
        vendor: "DEMO".into(),
        model: "LTO-5 HH".into(),
        revision: "Z5A1".into(),
        address: "6:0:3:0".into(),
    }
}

fn view() -> DriveView {
    DriveView {
        name: "DEMO LTO-5 HH".into(),
        ready: "ready".into(),
        loaded: true,
        props: vec![
            ("Model".into(), "DEMO LTO-5 HH (Z5A1)".into()),
            ("Serial number".into(), "DM5000123".into()),
            ("Status".into(), "ready".into()),
            (
                "Cartridge".into(),
                "LTO-5 data cartridge, write-protected".into(),
            ),
            ("Density".into(), "LTO-5 (58h)".into()),
            ("Block size".into(), "variable (1 byte to 8 MiB)".into()),
            ("Position".into(), "tape file 0, block 0".into()),
        ],
        alerts: Some(vec![Alert {
            flag: 0x14,
            name: "Clean now".into(),
            severity: "critical".into(),
        }]),
        notes: Vec::new(),
    }
}

fn tape_files() -> Vec<TapeFile> {
    vec![
        TapeFile {
            index: 0,
            image: "file-0000.bin".into(),
            blocks: 2_410,
            bytes: 2_410 * 65_536,
            bad_blocks: 2,
            format: "tar".into(),
            detail: "tar (GNU)".into(),
            ended_by: "filemark".into(),
        },
        TapeFile {
            index: 1,
            image: "file-0001.bin".into(),
            blocks: 380,
            bytes: 380 * 65_536,
            bad_blocks: 0,
            format: "cpio".into(),
            detail: "cpio (newc)".into(),
            ended_by: "filemark".into(),
        },
        TapeFile {
            index: 2,
            image: "file-0002.bin".into(),
            blocks: 4,
            bytes: 4 * 512,
            bad_blocks: 0,
            format: "unknown".into(),
            detail: "not a known archive".into(),
            ended_by: "end of data".into(),
        },
    ]
}

fn member(path: &str, size: u64, status: Status, damaged: &[(u64, u64)]) -> Member {
    let mut m = Member::new(path, if size == 0 { Kind::Dir } else { Kind::File });
    m.size = size;
    m.mtime = Some(1_262_300_400);
    for &(a, b) in damaged {
        m.damage(a, b);
    }
    if status == Status::Encrypted {
        m.encrypted = true;
    }
    m.status = status;
    if status != Status::Encrypted && status != Status::Unsupported {
        m.settle();
    }
    m
}

fn bkf_report(src: &Source) -> Report {
    let mut members = vec![
        member(
            "C/Users/user/Documents/budget-2009.xls",
            482_304,
            Status::Intact,
            &[],
        ),
        member(
            "C/Users/user/Documents/letters/notes.txt",
            2_048,
            Status::Intact,
            &[],
        ),
        member(
            "C/Users/user/Documents/letters/minutes.doc",
            96_256,
            Status::Damaged,
            &[(32_768, 49_152)],
        ),
        member(
            "C/Users/user/Pictures/2009/beach.jpg",
            3_145_728,
            Status::Intact,
            &[],
        ),
        member(
            "C/Users/user/Pictures/2009/harbour.jpg",
            2_621_440,
            Status::Lost,
            &[(0, 2_621_440)],
        ),
        member("D/Payroll/2009-12.dat", 65_536, Status::Encrypted, &[]),
        member("D/Payroll/2009-11.dat", 65_536, Status::Encrypted, &[]),
    ];
    if !src.next.is_empty() {
        members.push(member(
            "D/Shared/handbook.pdf",
            1_048_576,
            Status::Intact,
            &[],
        ));
    }
    let mut media = vec![Medium {
        sequence: 1,
        family_id: 0x4d2a_11c0,
        name: Some("Media created 01.01.2010 at 02:00".into()),
        software: Some("NTBackup".into()),
        mtf_major: 1,
        logical_block: 1024,
        soft_filemarks: true,
        continues: src.next.is_empty(),
        at: src.path.display().to_string(),
        ..Medium::default()
    }];
    for (i, n) in src.next.iter().enumerate() {
        media.push(Medium {
            sequence: i as u16 + 2,
            family_id: 0x4d2a_11c0,
            continuation: true,
            at: n.display().to_string(),
            ..media[0].clone()
        });
        let last = media.len() - 1;
        media[last].continues = false;
    }
    let sets = vec![
        DataSet {
            number: 1,
            name: Some("Nightly".into()),
            backup_type: Some("normal".into()),
            date: Some("2010-01-01 02:00".into()),
            user: Some("SERVER\\Administrator".into()),
            software: Some("NTBackup".into()),
            files: 5,
            bytes: 6_347_776,
            ended: true,
            corrupt_files: Some(0),
            ..DataSet::default()
        },
        DataSet {
            number: 2,
            name: Some("Payroll".into()),
            backup_type: Some("normal".into()),
            date: Some("2010-01-01 02:40".into()),
            software: Some("NTBackup".into()),
            encrypted: true,
            files: if src.next.is_empty() { 2 } else { 3 },
            bytes: 131_072,
            ended: !src.next.is_empty(),
            ..DataSet::default()
        },
    ];
    Report {
        input: src.path.display().to_string(),
        input_bytes: 9_437_184,
        format: "mtf".into(),
        detail: "Microsoft Tape Format (NTBackup)".into(),
        summary: Summary::of(&members),
        members,
        notes: if src.next.is_empty() {
            vec![
                "The backup continues on another tape or file: add it with Add next tape/file…"
                    .into(),
            ]
        } else {
            Vec::new()
        },
        mtf: Some(MtfInfo {
            media,
            sets,
            ..MtfInfo::default()
        }),
        complete: true,
        ..Report::default()
    }
}

fn tar_report(src: &Source) -> Report {
    let members = vec![
        member("home/", 0, Status::Intact, &[]),
        member(
            "home/user/projects/thesis.tex",
            184_320,
            Status::Intact,
            &[],
        ),
        member(
            "home/user/projects/data.csv",
            1_310_720,
            Status::Damaged,
            &[(655_360, 786_432)],
        ),
        member(
            "home/user/projects/figures/plot1.png",
            220_160,
            Status::Intact,
            &[],
        ),
        member(
            "home/user/projects/figures/plot2.png",
            198_656,
            Status::Lost,
            &[(0, 198_656)],
        ),
        member("home/user/mail/inbox.mbox", 41_943_040, Status::Intact, &[]),
    ];
    Report {
        input: src.path.display().to_string(),
        input_bytes: 157_941_760,
        missing_bytes: 131_072,
        format: "tar".into(),
        variant: Some("GNU".into()),
        detail: "tar (GNU)".into(),
        summary: Summary::of(&members),
        members,
        complete: true,
        ..Report::default()
    }
}

fn what(p: &Path) -> What {
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.ends_with(".bkf") {
        What::Bkf
    } else if name.starts_with("file-") && name.ends_with(".bin") {
        What::TapeFile
    } else if name.starts_with("tape-") {
        What::TapeFolder
    } else if p.extension().is_none() {
        What::Folder
    } else {
        What::File
    }
}

impl PagesD for DemoBackend {
    fn dt_drives(&self) -> Vec<Drive> {
        vec![demo_drive()]
    }

    fn dt_identify(&self, _node: &Path) -> Result<DriveView, String> {
        std::thread::sleep(self.delay);
        Ok(view())
    }

    fn dt_motion(&self, _node: &Path, m: Motion, allowed: bool) -> Result<String, String> {
        if !allowed {
            return Err("this moves the tape: switch on Allow tape motion first".into());
        }
        std::thread::sleep(self.delay * 4);
        Ok(format!("{}: done", motion_name(m)))
    }

    fn dt_read(
        &self,
        _node: &Path,
        o: &ReadOptions,
        stop: &Arc<AtomicBool>,
        ev: &mut dyn FnMut(TapeEvent),
    ) -> Result<ReadOutcome, String> {
        if let Some(b) = o.blocker() {
            return Err(b);
        }
        let files = tape_files();
        let mut p = ReadProgress::default();
        let mut done = Vec::new();
        let mut interrupted = false;
        'outer: for f in &files {
            p.file = f.index;
            p.file_blocks = 0;
            for b in 0..f.blocks {
                if stop.load(Ordering::Relaxed) {
                    interrupted = true;
                    break 'outer;
                }
                p.blocks += 1;
                p.file_blocks += 1;
                p.bytes += f.bytes / f.blocks;
                if f.bad_blocks > 0 && (b == 700 || b == 701) {
                    p.bad_blocks += 1;
                    ev(TapeEvent::Line(format!(
                        "bad block: tape file {} block {b}: MEDIUM ERROR (3/11/00)",
                        f.index
                    )));
                }
                if b % 64 == 0 {
                    ev(TapeEvent::Progress(p));
                    std::thread::sleep(self.delay);
                }
            }
            p.files_done += 1;
            p.file_blocks = 0;
            ev(TapeEvent::Line(format!(
                "tape file {}: {} blocks, ended by {}",
                f.index, f.blocks, f.ended_by
            )));
            ev(TapeEvent::Progress(p));
            done.push(f.clone());
        }
        let bad = done.iter().map(|f| f.bad_blocks).sum();
        Ok(ReadOutcome {
            out: o.out.clone(),
            drive: "DEMO LTO-5 HH".into(),
            blocks: done.iter().map(|f| f.blocks).sum(),
            bytes: done.iter().map(|f| f.bytes).sum(),
            bad_blocks: bad,
            files: done,
            end: if interrupted {
                "interrupted".into()
            } else {
                "end of data".into()
            },
            stopped_on_error: false,
            notes: Vec::new(),
            whole: None,
        })
    }

    fn dt_parent(&self) -> PathBuf {
        PathBuf::from(DEMO_TAPES)
    }

    fn dt_exists(&self, _p: &Path) -> bool {
        false
    }

    fn arch_what(&self, p: &Path) -> What {
        what(p)
    }

    fn arch_open(
        &self,
        src: &Source,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Opened, String> {
        let w = what(&src.path);
        if !w.opens() {
            return Err(format!("{}: open one of its tape files", w.text()));
        }
        for i in 0..4 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            ev(JobEvent::Fraction(
                Some(i as f64 / 4.0),
                format!("{} %", i * 25),
            ));
            std::thread::sleep(self.delay);
        }
        let report = if w == What::Bkf {
            bkf_report(src)
        } else {
            tar_report(src)
        };
        Ok(Opened {
            source: src.clone(),
            what: w,
            map: (w == What::TapeFile).then(|| src.path.with_file_name("tape.map")),
            report,
        })
    }

    fn arch_extract(
        &self,
        req: &ExtractRequest,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Extracted, String> {
        if let Some(b) = req.blocker() {
            return Err(b);
        }
        let report = if what(&req.source.path) == What::Bkf {
            bkf_report(&req.source)
        } else {
            tar_report(&req.source)
        };
        let chosen = |p: &str| {
            req.paths.is_empty()
                || req
                    .paths
                    .iter()
                    .any(|c| c == p || p.starts_with(&format!("{}/", c.trim_end_matches('/'))))
        };
        let mut x = ExtractReport {
            output: req.out.display().to_string(),
            ..ExtractReport::default()
        };
        let n = report.members.len().max(1);
        for (i, m) in report.members.iter().enumerate() {
            if stop.load(Ordering::Relaxed) {
                return Err("Cancelled: the files written so far are kept".into());
            }
            ev(JobEvent::Fraction(
                Some(i as f64 / n as f64),
                format!("Extracting {}", m.path),
            ));
            std::thread::sleep(self.delay);
            if !chosen(&m.path) || m.kind == Kind::Dir {
                continue;
            }
            let reason = match m.status {
                Status::Intact => None,
                Status::Damaged if req.include_damaged => None,
                Status::Damaged => Some("damaged (Include damaged files is off)"),
                Status::Lost => Some("lost: none of its data was recovered"),
                Status::Encrypted => Some("encrypted: never decrypted"),
                Status::Unsupported => Some("stored in a way this version cannot read"),
            };
            match reason {
                Some(r) => x.skipped.push(drivesalvage_appcore::archives::NotWritten {
                    path: m.path.clone(),
                    reason: r.into(),
                }),
                None => {
                    x.bytes_written += m.size;
                    x.written.push(Written {
                        path: m.path.clone(),
                        output: req.out.join(&m.path).display().to_string(),
                        kind: m.kind,
                        bytes: m.size,
                        damaged: m.status == Status::Damaged,
                        damaged_bytes: m.damaged_bytes(),
                    })
                }
            }
        }
        ev(JobEvent::Fraction(Some(1.0), "Done".into()));
        Ok(Extracted {
            out: req.out.clone(),
            report: x,
            complete: true,
        })
    }
}
