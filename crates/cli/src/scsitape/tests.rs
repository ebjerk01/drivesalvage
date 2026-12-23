// SPDX-License-Identifier: GPL-3.0-or-later
//! `tape` against a simulated tape drive: files of variable blocks with
//! filemarks, the end of data, bad blocks that recover, that the failed READ
//! passes, and that must be spaced over.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::*;
use drivesalvage_core::scsi::{inquiry as inqb, log as lgb, ssc as sscb};
use drivesalvage_transport::mmc::fixed_sense;
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};

/// A tape: `files` of blocks, then the end of data.
#[derive(Default)]
struct SimTape {
    files: Vec<Vec<Vec<u8>>>,
    file: usize,
    block: usize,
    /// (file, block) -> failures left before it reads.
    bad: HashMap<(usize, usize), u32>,
    /// A failed READ leaves the tape after the block (as SSC drives do).
    advance_on_error: bool,
    /// Lists log page 12h (else only 2Eh).
    page12: bool,
    cdbs: Rc<RefCell<Vec<Vec<u8>>>>,
}

fn be24(c: &[u8]) -> usize {
    (usize::from(c[2]) << 16) | (usize::from(c[3]) << 8) | usize::from(c[4])
}

impl SimTape {
    fn object(&self) -> u32 {
        let before: usize = self.files[..self.file.min(self.files.len())]
            .iter()
            .map(|f| f.len() + 1)
            .sum();
        (before + self.block) as u32
    }

    fn sense(key: u8, asc: u8, ascq: u8, info: Option<u32>, bits: u8) -> Vec<u8> {
        let mut s = fixed_sense(key, asc, ascq, info);
        s[2] |= bits;
        s
    }

    fn read(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        let len = be24(cdb);
        if self.file >= self.files.len() {
            return MmcReply::Check {
                sense: Self::sense(8, 0, 5, Some(len as u32), 0),
                transferred: 0,
            };
        }
        if self.block == self.files[self.file].len() {
            self.file += 1;
            self.block = 0;
            return MmcReply::Check {
                sense: Self::sense(0, 0, 1, Some(len as u32), 0x80),
                transferred: 0,
            };
        }
        if let Some(left) = self.bad.get_mut(&(self.file, self.block)) {
            if *left > 0 {
                *left -= 1;
                if self.advance_on_error {
                    self.block += 1;
                }
                return MmcReply::Check {
                    sense: Self::sense(3, 0x11, 0, Some(len as u32), 0),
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
                sense: Self::sense(0, 0, 0, Some(residue as i32 as u32), 0x20),
                transferred: n,
            }
        }
    }
}

impl MmcDevice for SimTape {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        self.cdbs.borrow_mut().push(cdb.to_vec());
        let data = |buf: &mut [u8], d: &[u8]| {
            let n = d.len().min(buf.len());
            buf[..n].copy_from_slice(&d[..n]);
            MmcReply::Good { transferred: n }
        };
        match cdb[0] {
            0x00 => MmcReply::Good { transferred: 0 },
            0x12 if cdb[1] & 1 == 0 => {
                data(buf, &inqb::build(1, "TANDBERG", "LTO-4 HH", "W61T", 5))
            }
            0x12 => match cdb[2] {
                0x00 => data(buf, &vpd::build(1, 0, &[0x00, 0x80])),
                0x80 => data(buf, &vpd::build(1, 0x80, b"SIMTAPE01")),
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
                    (0x0400, 1, b"TANDBERG"),
                    (0x0401, 1, b"CART0001"),
                    (0x0220, 0, &1000u64.to_be_bytes()),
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
                0x00 => {
                    let p: &[u8] = if self.page12 {
                        &[0, 0x0c, 0x12, 0x2e]
                    } else {
                        &[0, 0x0c, 0x2e]
                    };
                    let mut b = vec![0, 0, 0, p.len() as u8];
                    b.extend_from_slice(p);
                    data(buf, &b)
                }
                0x12 => {
                    // Flags 3 (hard error) and 20 (clean now).
                    let bits: u64 = (1 << (64 - 3)) | (1 << (64 - 20));
                    data(buf, &lgb::build(0x12, &[(0, &bits.to_be_bytes())]))
                }
                0x2e => data(buf, &lgb::build(0x2e, &[(3, &[1]), (4, &[0])])),
                _ => MmcReply::sense(5, 0x24, 0),
            },
            0x08 => self.read(cdb, buf),
            0x11 => {
                let count = be24(cdb);
                if cdb[1] == 1 {
                    for _ in 0..count {
                        self.file += 1;
                        self.block = 0;
                    }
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

fn tape() -> SimTape {
    let mut cpio = b"070701".to_vec();
    cpio.resize(5120, 7);
    SimTape {
        files: vec![
            vec![tar_block(), vec![1; 10240], vec![2; 4000]],
            vec![cpio, vec![3; 512], vec![4; 512], vec![5; 512]],
            vec![b"hello, tape".to_vec()],
        ],
        page12: true,
        ..SimTape::default()
    }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-tape-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    d
}

fn run_read(sim: SimTape, o: &ReadOpts) -> (Result<TapeReadReport, String>, Vec<Vec<u8>>) {
    let cdbs = sim.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(sim);
    let r = read(&mut t, o, &|| false, &mut io::sink());
    let c = cdbs.borrow().clone();
    (r, c)
}

/// Every command sent is a read, a query, or SPACE forward (no motion
/// unless asked).
fn only_reads(cdbs: &[Vec<u8>], motion: bool) {
    for c in cdbs {
        let ok = matches!(
            c[0],
            0x00 | 0x12 | 0x05 | 0x1a | 0x44 | 0x8c | 0x34 | 0x08 | 0x4d
        ) || (c[0] == 0x11 && c[1] <= 1)
            || (motion && matches!(c[0], 0x01 | 0x1b));
        assert!(ok, "unexpected command {c:02x?}");
        if c[0] == 0x4d {
            assert_ne!(c[2] & 0x3f, 0x2e, "TapeAlert 2Eh read without consent");
        }
    }
}

#[test]
fn identify_reads_the_cartridge_without_clearing_tapealert() {
    let sim = tape();
    let cdbs = sim.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(sim);
    let r = identify(&mut t, false).unwrap();
    assert_eq!(r.inquiry.vendor, "TANDBERG");
    assert_eq!(r.serial.as_deref(), Some("SIMTAPE01"));
    assert_eq!(r.ready, "ready");
    assert_eq!(r.block_limits.as_ref().unwrap().max_block_len, 1 << 20);
    let m = r.mode.as_ref().unwrap();
    assert_eq!((m.density_code, m.block_len), (Some(0x46), Some(0)));
    assert!(m.compression.as_ref().unwrap().enabled);
    assert_eq!(r.position.as_ref().unwrap().block, Some(0));
    assert_eq!(ssc::attribute(&r.attributes, 0x0401), Some("CART0001"));
    assert_eq!(r.lifetime_written_bytes, Some(1000 << 20));
    let flags: Vec<u16> = r
        .tapealert
        .as_ref()
        .unwrap()
        .iter()
        .map(|f| f.flag)
        .collect();
    assert_eq!(flags, [3, 20]);
    assert_eq!(r.tapealert_page.as_deref(), Some("12h"));
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    only_reads(&cdbs.borrow(), false);
    let text = render_identify(&r);
    assert!(
        text.contains("LTO-4") && text.contains("variable"),
        "{text}"
    );

    // A drive with only page 2Eh: not read unless allowed.
    let mut sim = tape();
    sim.page12 = false;
    let mut t = MockTransport::new().with_mmc(sim);
    let r = identify(&mut t, false).unwrap();
    assert!(r.tapealert.is_none());
    assert!(
        r.notes.iter().any(|n| n.contains("clears")),
        "{:?}",
        r.notes
    );
    let mut sim = tape();
    sim.page12 = false;
    let mut t = MockTransport::new().with_mmc(sim);
    let r = identify(&mut t, true).unwrap();
    assert_eq!(r.tapealert_page.as_deref(), Some("2Eh"));
    assert_eq!(r.tapealert.unwrap()[0].flag, 3);
}

#[test]
fn reads_every_file_into_its_own_image() {
    let out = tmp("files");
    let o = ReadOpts {
        out: out.clone(),
        ..ReadOpts::default()
    };
    let (r, cdbs) = run_read(tape(), &o);
    let r = r.unwrap();
    assert_eq!(r.files.len(), 3);
    assert_eq!(r.end, "end of the recorded data (BLANK CHECK)");
    assert!(!r.stopped_on_error);
    let f0 = &r.files[0];
    assert_eq!((f0.blocks, f0.bytes), (3, 10240 + 10240 + 4000));
    assert_eq!(f0.format.detail, "tar (POSIX ustar)");
    assert_eq!(f0.block_sizes.get(&10240), Some(&2));
    assert_eq!(f0.first_position, Some(0));
    assert_eq!(r.files[1].format.detail, "cpio (SVR4 newc)");
    assert_eq!(r.files[1].first_position, Some(4));
    assert_eq!(r.files[2].format.format, "unknown");
    let img = fs::read(out.join("file-0000.bin")).unwrap();
    assert_eq!(img.len(), 24480);
    assert_eq!(&img[20480..], &[2u8; 4000][..]);
    assert_eq!(fs::read(out.join("file-0002.bin")).unwrap(), b"hello, tape");
    assert!(
        !out.join("file-0003.bin").exists(),
        "no image after the end of data"
    );
    let map = fs::read_to_string(out.join("tape.map")).unwrap();
    assert!(
        map.contains("0\t0\t3\t24480\t4000x1,10240x2\t0\ttar (POSIX ustar)\tfilemark"),
        "{map}"
    );
    let j: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(out.join("report.json")).unwrap()).unwrap();
    assert_eq!(j["files"][1]["blocks"], 4);
    only_reads(&cdbs, false);
    // The directory is not empty any more: refused.
    let (r, _) = run_read(tape(), &o);
    assert!(r.unwrap_err().contains("not empty"));
    fs::remove_dir_all(out).unwrap();
}

#[test]
fn bad_blocks_are_retried_passed_or_spaced_over_and_recorded() {
    let out = tmp("bad");
    let mut sim = tape();
    sim.bad.insert((0, 1), 1); // recovers on the retry
    sim.bad.insert((1, 2), 99); // never reads: spaced over
    let o = ReadOpts {
        out: out.clone(),
        ..ReadOpts::default()
    };
    let (r, cdbs) = run_read(sim, &o);
    let r = r.unwrap();
    assert!(r.files[0].bad_blocks.is_empty(), "recovered on a retry");
    assert_eq!(r.files[0].bytes, 24480);
    let b = &r.files[1].bad_blocks;
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!((b[0].block_in_file, b[0].position), (2, Some(6)));
    assert!(
        b[0].action.contains("spaced over after 2 retries"),
        "{}",
        b[0].action
    );
    assert!(b[0].what.starts_with("medium error"), "{}", b[0].what);
    assert_eq!(r.files[1].blocks, 4);
    assert_eq!(r.files[1].bytes, 5120 + 512 + 512);
    assert_eq!(r.bad_blocks, 1);
    assert_eq!(r.files[2].first_position, Some(9));
    assert_eq!(cdbs.iter().filter(|c| c[0] == 0x11 && c[1] == 0).count(), 1);
    let map = fs::read_to_string(out.join("tape.map")).unwrap();
    assert!(map.contains("bad\t1\t2\t6\tspaced over"), "{map}");
    fs::remove_dir_all(&out).unwrap();

    // A drive that moves past the bad block on the failed READ: no SPACE.
    let mut sim = tape();
    sim.bad.insert((1, 2), 99);
    sim.advance_on_error = true;
    let (r, cdbs) = run_read(sim, &o);
    let r = r.unwrap();
    let b = &r.files[1].bad_blocks;
    assert!(
        b[0].action.starts_with("passed by the failed READ"),
        "{b:?}"
    );
    assert!(cdbs.iter().all(|c| c[0] != 0x11), "no SPACE needed");
    assert_eq!(r.files[2].first_position, Some(9));
    fs::remove_dir_all(out).unwrap();
}

#[test]
fn many_bad_blocks_skip_the_rest_of_the_file() {
    let out = tmp("many");
    let mut sim = tape();
    sim.files[1] = vec![vec![9; 512]; 30];
    for b in 1..30 {
        sim.bad.insert((1, b), 99);
    }
    sim.advance_on_error = true;
    let o = ReadOpts {
        out: out.clone(),
        max_errors: 5,
        ..ReadOpts::default()
    };
    let (r, cdbs) = run_read(sim, &o);
    let r = r.unwrap();
    assert_eq!(r.files[1].bad_blocks.len(), 5);
    assert!(
        r.files[1].ended_by.contains("spaced over"),
        "{}",
        r.files[1].ended_by
    );
    assert_eq!(r.files.len(), 3, "the next file is read");
    assert_eq!(r.files[2].bytes, 11);
    assert_eq!(cdbs.iter().filter(|c| c[0] == 0x11 && c[1] == 1).count(), 1);
    fs::remove_dir_all(out).unwrap();
}

#[test]
fn stops_at_two_filemarks_and_at_max_files() {
    let out = tmp("fm");
    let mut sim = tape();
    sim.files.insert(1, Vec::new());
    sim.files.insert(1, Vec::new());
    let o = ReadOpts {
        out: out.clone(),
        ..ReadOpts::default()
    };
    let (r, _) = run_read(sim, &o);
    let r = r.unwrap();
    assert!(r.end.starts_with("two filemarks in a row"), "{}", r.end);
    assert_eq!(r.files.len(), 3);
    fs::remove_dir_all(&out).unwrap();
    let o = ReadOpts {
        out: out.clone(),
        max_files: Some(1),
        ..ReadOpts::default()
    };
    let (r, _) = run_read(tape(), &o);
    let r = r.unwrap();
    assert_eq!(r.files.len(), 1);
    assert_eq!(r.end, "--max-files 1 reached");
    fs::remove_dir_all(out).unwrap();
}

#[test]
fn an_overlength_block_is_kept_truncated_and_recorded() {
    let out = tmp("long");
    let o = ReadOpts {
        out: out.clone(),
        buffer: Some(8192),
        max_files: Some(1),
        ..ReadOpts::default()
    };
    let (r, _) = run_read(tape(), &o);
    let r = r.unwrap();
    let f = &r.files[0];
    assert_eq!(f.bytes, 8192 + 8192 + 4000);
    assert_eq!(f.bad_blocks.len(), 2);
    assert!(f.bad_blocks[0].action.contains("larger --buffer"));
    fs::remove_dir_all(out).unwrap();
}

#[test]
fn tape_motion_needs_consent() {
    let out = tmp("motion");
    let o = ReadOpts {
        out: out.clone(),
        rewind: true,
        ..ReadOpts::default()
    };
    let (r, cdbs) = run_read(tape(), &o);
    assert!(r.unwrap_err().contains("--allow-tape-motion"));
    assert!(cdbs.iter().all(|c| c[0] != 0x01));
    let o = ReadOpts {
        allow_tape_motion: true,
        ..o
    };
    let mut sim = tape();
    sim.file = 1; // not at the start
    let (r, cdbs) = run_read(sim, &o);
    assert_eq!(r.unwrap().files.len(), 3, "rewound to the start first");
    assert_eq!(cdbs.iter().filter(|c| c[0] == 0x01).count(), 1);
    only_reads(&cdbs, true);
    fs::remove_dir_all(&out).unwrap();

    // tape rewind/unload without the flag: refused before any I/O.
    let sim = tape();
    let cdbs = sim.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(sim);
    let c = parse(&["unload".into(), "/dev/nst0".into()])
        .unwrap()
        .unwrap();
    let d = exec_on(&mut t, &c, &|| false, &mut io::sink());
    assert_eq!(d.code, 1);
    assert!(d.err.contains("--allow-tape-motion"));
    assert!(cdbs.borrow().is_empty());
    let c = parse(&[
        "unload".into(),
        "/dev/nst0".into(),
        "--allow-tape-motion".into(),
    ])
    .unwrap()
    .unwrap();
    let d = exec_on(&mut t, &c, &|| false, &mut io::sink());
    assert_eq!(d.code, 0, "{}", d.err);
    assert_eq!(cdbs.borrow().last().unwrap(), &vec![0x1b, 0, 0, 0, 0, 0]);
    // A started read with the motion flag but not --rewind sends no REWIND.
    let _ = fs::remove_dir_all(&out);
}

#[test]
fn not_a_tape_is_refused() {
    struct Disk;
    impl MmcDevice for Disk {
        fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            if cdb[0] == 0x12 {
                let d = inqb::build(0, "SEAGATE", "ST373455LW", "0003", 5);
                buf[..96].copy_from_slice(&d[..96]);
                return MmcReply::Good { transferred: 96 };
            }
            MmcReply::sense(5, 0x20, 0)
        }
    }
    let mut t = MockTransport::new().with_mmc(Disk);
    let e = identify(&mut t, false).unwrap_err();
    assert!(e.error.contains("not a tape drive"), "{}", e.error);
    let o = ReadOpts {
        out: tmp("disk"),
        ..ReadOpts::default()
    };
    let e = read(&mut t, &o, &|| false, &mut io::sink()).unwrap_err();
    assert!(e.contains("not a tape drive"));
    assert!(!o.out.exists(), "nothing created for a refused device");
}

#[test]
fn command_line() {
    let p = |a: &[&str]| parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert!(p(&[]).unwrap().is_none());
    assert!(p(&["read", "/dev/nst0"]).unwrap_err().contains("OUTDIR"));
    assert!(p(&["read", "/dev/nst0", "o", "--buffer", "0"]).is_err());
    assert!(p(&["identify", "/dev/nst0", "--write"])
        .unwrap_err()
        .contains("unknown option"));
    assert!(p(&["erase", "/dev/nst0"])
        .unwrap_err()
        .contains("unknown tape command"));
    match p(&[
        "read",
        "/dev/nst0",
        "out",
        "--max-files",
        "2",
        "--retries",
        "0",
    ])
    .unwrap()
    .unwrap()
    {
        TapeCmd::Read { opts, .. } => {
            assert_eq!((opts.max_files, opts.retries), (Some(2), 0));
            assert_eq!(opts.out, PathBuf::from("out"));
        }
        c => panic!("{c:?}"),
    }
}

#[test]
fn classify_never_panics_on_odd_sense() {
    // Any sense bytes, any residue: no panic, no read past the buffer.
    let mut r = 0x1234_5678u32;
    for _ in 0..5000 {
        r ^= r << 13;
        r ^= r >> 17;
        r ^= r << 5;
        let mut s = fixed_sense((r & 15) as u8, 0, 0, Some(r.rotate_left(7)));
        s[2] |= (r >> 8) as u8 & 0xe0;
        let resp = ScsiResponse {
            status: 2,
            transferred: (r >> 3) as usize % 9000,
            sense_bytes: s,
        };
        let fixed = (r & 1 == 0).then_some(512);
        if let Got::Data { bytes, .. } = classify(&resp, 4096, fixed, 8) {
            assert!(bytes <= 4096);
        }
    }
}
