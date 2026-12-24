// SPDX-License-Identifier: GPL-3.0-or-later
//! Tape drives from a fake sysfs, and identify, read and tape motion on a
//! simulated tape drive (the transport's mock): only read commands unless
//! tape motion is allowed, live counts, refusals.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use drivesalvage_core::scsi::{inquiry as inqb, log as lgb, ssc as sscb, vpd};
use drivesalvage_transport::mmc::fixed_sense;
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};

use super::*;

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-appcore-dt-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    d
}

#[test]
fn drives_come_from_sysfs() {
    let root = tmp("sys");
    let dev = |addr: &str, ty: &str, vendor: &str, model: &str, nodes: &[&str], sg: &str| {
        let d = root.join("sys/bus/scsi/devices").join(addr);
        fs::create_dir_all(d.join("scsi_tape")).unwrap();
        fs::write(d.join("type"), format!("{ty}\n")).unwrap();
        fs::write(d.join("vendor"), format!("{vendor}  \n")).unwrap();
        fs::write(d.join("model"), model).unwrap();
        fs::write(d.join("rev"), "0001").unwrap();
        for n in nodes {
            fs::create_dir_all(d.join("scsi_tape").join(n)).unwrap();
        }
        if !sg.is_empty() {
            fs::create_dir_all(d.join("scsi_generic").join(sg)).unwrap();
        }
    };
    dev(
        "2:0:0:0",
        "1",
        "HP",
        "Ultrium 5-SCSI",
        &["st1", "st1a", "nst1", "nst1a", "nst1l"],
        "sg3",
    );
    dev("3:0:0:0", "1", "DSTEST", "scsi_debug", &["st0", "nst0"], "");
    dev("4:0:0:0", "0", "ATA", "Disk", &[], "sg0");
    let v = list_in(&root);
    assert_eq!(v.len(), 2, "{v:?}");
    assert_eq!(v[0].node, PathBuf::from("/dev/nst0"));
    assert_eq!(v[0].sg, None);
    assert_eq!(v[1].node, PathBuf::from("/dev/nst1"));
    assert_eq!(v[1].sg, Some(PathBuf::from("/dev/sg3")));
    assert_eq!(v[1].name(), "HP Ultrium 5-SCSI");
    assert_eq!(v[1].address, "2:0:0:0");
    assert!(list_in(&root.join("nothing")).is_empty());
    fs::remove_dir_all(root).unwrap();
}

/// A tape: files of blocks, then the end of data.
#[derive(Default)]
struct Sim {
    files: Vec<Vec<Vec<u8>>>,
    file: usize,
    block: usize,
    bad: HashMap<(usize, usize), u32>,
    cdbs: Rc<RefCell<Vec<Vec<u8>>>>,
}

fn be24(c: &[u8]) -> usize {
    (usize::from(c[2]) << 16) | (usize::from(c[3]) << 8) | usize::from(c[4])
}

fn sense(key: u8, asc: u8, ascq: u8, info: Option<u32>, bits: u8) -> Vec<u8> {
    let mut s = fixed_sense(key, asc, ascq, info);
    s[2] |= bits;
    s
}

impl Sim {
    fn object(&self) -> u32 {
        let before: usize = self.files[..self.file.min(self.files.len())]
            .iter()
            .map(|f| f.len() + 1)
            .sum();
        (before + self.block) as u32
    }

    fn read(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        let len = be24(cdb);
        if self.file >= self.files.len() {
            return MmcReply::Check {
                sense: sense(8, 0, 5, Some(len as u32), 0),
                transferred: 0,
            };
        }
        if self.block == self.files[self.file].len() {
            self.file += 1;
            self.block = 0;
            return MmcReply::Check {
                sense: sense(0, 0, 1, Some(len as u32), 0x80),
                transferred: 0,
            };
        }
        if let Some(left) = self.bad.get_mut(&(self.file, self.block)) {
            if *left > 0 {
                *left -= 1;
                self.block += 1;
                return MmcReply::Check {
                    sense: sense(3, 0x11, 0, Some(len as u32), 0),
                    transferred: 0,
                };
            }
        }
        let d = &self.files[self.file][self.block];
        self.block += 1;
        let n = d.len().min(len);
        buf[..n].copy_from_slice(&d[..n]);
        if d.len() == len {
            MmcReply::Good { transferred: n }
        } else {
            let residue = len as i64 - d.len() as i64;
            MmcReply::Check {
                sense: sense(0, 0, 0, Some(residue as i32 as u32), 0x20),
                transferred: n,
            }
        }
    }
}

impl MmcDevice for Sim {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        self.cdbs.borrow_mut().push(cdb.to_vec());
        let data = |buf: &mut [u8], d: &[u8]| {
            let n = d.len().min(buf.len());
            buf[..n].copy_from_slice(&d[..n]);
            MmcReply::Good { transferred: n }
        };
        match cdb[0] {
            0x00 => MmcReply::Good { transferred: 0 },
            0x12 if cdb[1] & 1 == 0 => data(buf, &inqb::build(1, "DSTEST", "SIM LTO", "0001", 5)),
            0x12 => match cdb[2] {
                0x00 => data(buf, &vpd::build(1, 0, &[0x00, 0x80])),
                0x80 => data(buf, &vpd::build(1, 0x80, b"SIMTAPE02")),
                _ => MmcReply::sense(5, 0x24, 0),
            },
            0x05 => data(buf, &[0, 0x10, 0, 0, 0, 1]),
            0x1a => {
                let mut m = vec![0u8, 0, 0x10, 8, 0x46, 0, 0, 0, 0, 0, 0, 0];
                m.extend_from_slice(&[0x0f, 0x0e, 0xc0, 0x80, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0]);
                m[0] = (m.len() - 1) as u8;
                data(buf, &m)
            }
            0x44 => data(buf, &[0, 2, 0, 0]),
            0x8c => data(
                buf,
                &sscb::build_attributes(&[
                    (0x0401, 1, b"CART0002"),
                    (0x0220, 0, &7u64.to_be_bytes()),
                ]),
            ),
            0x34 => {
                let mut b = [0u8; 20];
                let o = self.object();
                if o == 0 {
                    b[0] = 0x80;
                }
                b[4..8].copy_from_slice(&o.to_be_bytes());
                b[8..12].copy_from_slice(&o.to_be_bytes());
                data(buf, &b)
            }
            0x4d => match cdb[2] & 0x3f {
                0x00 => data(buf, &[0, 0, 0, 3, 0, 0x12, 0x2e]),
                0x12 => {
                    let bits: u64 = 1 << (64 - 20);
                    data(buf, &lgb::build(0x12, &[(0, &bits.to_be_bytes())]))
                }
                _ => MmcReply::sense(5, 0x24, 0),
            },
            0x08 => self.read(cdb, buf),
            0x11 => {
                let count = be24(cdb);
                if cdb[1] == 1 {
                    self.file += count;
                    self.block = 0;
                } else {
                    self.block = (self.block + count).min(self.files[self.file].len());
                }
                MmcReply::Good { transferred: 0 }
            }
            0x01 => {
                self.file = 0;
                self.block = 0;
                MmcReply::Good { transferred: 0 }
            }
            0x1b => MmcReply::Good { transferred: 0 },
            _ => MmcReply::sense(5, 0x20, 0),
        }
    }
}

fn tar_block() -> Vec<u8> {
    let mut h = vec![0u8; 10240];
    h[..5].copy_from_slice(b"a.txt");
    h[257..263].copy_from_slice(b"ustar\0");
    h
}

fn sim() -> Sim {
    Sim {
        files: vec![
            vec![tar_block(), vec![1; 10240], vec![2; 4000]],
            vec![b"hello, tape".to_vec()],
        ],
        ..Sim::default()
    }
}

/// Only queries and reads (and SPACE forward); tape motion only when asked.
fn only_reads(cdbs: &[Vec<u8>], motion: bool) {
    for c in cdbs {
        let ok = matches!(
            c[0],
            0x00 | 0x12 | 0x05 | 0x1a | 0x44 | 0x8c | 0x34 | 0x08 | 0x4d
        ) || (c[0] == 0x11 && c[1] <= 1)
            || (motion && matches!(c[0], 0x01 | 0x1b));
        assert!(ok, "unexpected command {c:02x?}");
        if c[0] == 0x4d {
            assert_ne!(
                c[2] & 0x3f,
                0x2e,
                "TapeAlert 2Eh (clears the flags) was read"
            );
        }
    }
}

#[test]
fn identify_shows_the_cartridge_and_tapealert_without_clearing_it() {
    let s = sim();
    let cdbs = s.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(s);
    let v = identify_on(&mut t).unwrap();
    assert_eq!(v.name, "DSTEST SIM LTO");
    assert!(v.loaded);
    let get = |k: &str| v.props.iter().find(|(a, _)| a == k).map(|(_, b)| b.clone());
    assert_eq!(get("Serial").as_deref(), Some("SIMTAPE02"));
    assert_eq!(get("Block size").as_deref(), Some("variable"));
    assert!(get("Density").unwrap().contains("46h"), "{:?}", v.props);
    assert_eq!(
        get("Position").as_deref(),
        Some("at the beginning of the tape")
    );
    assert!(
        v.props.iter().any(|(k, _)| k.starts_with("Cartridge ")),
        "{:?}",
        v.props
    );
    let a = v.alerts.as_ref().unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].flag, 20);
    only_reads(&cdbs.borrow(), false);
}

#[test]
fn a_read_reports_live_counts_and_only_reads() {
    let out = tmp("read");
    let mut s = sim();
    s.bad.insert((0, 1), 5); // never recovers: passed by the failed READ
    let cdbs = s.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(s);
    let o = ReadOptions {
        out: out.clone(),
        retries: 1,
        ..ReadOptions::default()
    };
    assert_eq!(o.blocker(), None);
    let mut events = Vec::new();
    let r = read_on(&mut t, &o, &|| false, &mut |e| events.push(e)).unwrap();
    assert_eq!(r.files.len(), 2);
    assert_eq!(r.bad_blocks, 1);
    assert_eq!(r.files[0].format, "tar");
    assert!(r.files[0].opens());
    assert!(!r.files[1].opens());
    assert_eq!(r.whole, None);
    assert!(r.verdict().starts_with("2 tape files"), "{}", r.verdict());
    assert!(r.verdict().contains("1 bad block"), "{}", r.verdict());
    let last = events
        .iter()
        .rev()
        .find_map(|e| match e {
            TapeEvent::Progress(p) => Some(*p),
            _ => None,
        })
        .unwrap();
    assert_eq!((last.files_done, last.bad_blocks), (2, 1));
    assert_eq!(last.blocks, r.blocks);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TapeEvent::Line(l) if l.contains("bad block"))),
        "{events:?}"
    );
    assert!(out.join("file-0000.bin").is_file() && out.join("report.json").is_file());
    only_reads(&cdbs.borrow(), false);
    // Not empty now: refused before anything is sent.
    let b = o.blocker().unwrap();
    assert!(b.contains("not empty"), "{b}");
    fs::remove_dir_all(out).unwrap();
}

#[test]
fn tape_motion_needs_the_opt_in() {
    let out = tmp("motion");
    let o = ReadOptions {
        out: out.clone(),
        rewind: true,
        ..ReadOptions::default()
    };
    assert!(o.blocker().unwrap().contains("Allow tape motion"));
    assert!(o
        .argv(Path::new("/dev/nst0"))
        .contains(&"--rewind".to_owned()));
    let s = sim();
    let cdbs = s.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(s);
    assert!(motion_on(&mut t, Motion::Rewind, false).is_err());
    assert!(cdbs.borrow().is_empty(), "nothing sent without the opt-in");
    assert!(motion(Path::new("/dev/nst0"), Motion::Unload, false)
        .unwrap_err()
        .contains("Allow tape motion"));
    assert_eq!(
        motion_on(&mut t, Motion::Rewind, true).unwrap(),
        "REWIND: done"
    );
    assert!(cdbs.borrow().iter().any(|c| c[0] == 0x01));
    // With the opt-in, a read may rewind first.
    let s = sim();
    let cdbs = s.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(s);
    let o = ReadOptions {
        allow_motion: true,
        ..o
    };
    assert_eq!(o.blocker(), None);
    read_on(&mut t, &o, &|| false, &mut |_| {}).unwrap();
    assert_eq!(cdbs.borrow().iter().filter(|c| c[0] == 0x01).count(), 1);
    only_reads(&cdbs.borrow(), true);
    let _ = fs::remove_dir_all(out);
}

#[test]
fn a_stopped_read_keeps_what_it_has() {
    let out = tmp("stop");
    let mut t = MockTransport::new().with_mmc(sim());
    let o = ReadOptions {
        out: out.clone(),
        ..ReadOptions::default()
    };
    let r = read_on(&mut t, &o, &|| true, &mut |_| {}).unwrap();
    assert!(r.stopped_on_error);
    assert_eq!(r.end, "interrupted");
    assert!(out.join("report.json").is_file());
    fs::remove_dir_all(out).unwrap();
}
