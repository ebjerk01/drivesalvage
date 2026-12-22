// SPDX-License-Identifier: GPL-3.0-or-later
//! A simulated CD/DVD drive for the optical tests: answers the allow-listed MMC
//! read commands from an in-memory disc whose damaged sectors behave differently
//! on every read. Test code only; generated data, no fixtures.
//!
//! Provenance: original code; response layouts from MMC-6 (Tables 92, 347, 365,
//! 476, 481, 483, 494, 662), MMC-3 Table 361 and SPC-4 (INQUIRY, sense data).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use drivesalvage_cdsector::synth::{random_sector, Rng};
use drivesalvage_cdsector::{user_data, BitOrder, C2Map, Mode as CdMode, SECTOR_SIZE};
use drivesalvage_transport::mmc::{
    fixed_sense, C2Field, MainChannel, ReadCdRequest, KEY_ILLEGAL_REQUEST, KEY_MEDIUM_ERROR,
    KEY_NOT_READY,
};
use drivesalvage_transport::mock::{MmcDevice, MmcReply};

/// Medium in the drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Cd,
    Dvd,
}

/// How a damaged sector behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// Every read fails with MEDIUM ERROR 11h/00h.
    Hard,
    /// The first `n` reads fail, later reads succeed.
    Flaky(u32),
    /// Raw reads: a third of the sector, a different third on each read, arrives
    /// corrupted and C2-flagged (one read cannot be corrected, two can be voted).
    /// Cooked reads fail.
    Smeared,
    /// Raw reads: a few C2-flagged bytes are wrong (ECC repairs them). Cooked
    /// reads succeed (the drive corrected them).
    Light,
    /// Raw reads: many wrong bytes and no C2 flags (a lying drive). Cooked reads
    /// fail.
    Garbage,
}

/// The disc: sector contents and damage.
#[derive(Debug, Clone)]
pub struct Disc {
    pub media: Media,
    /// CD: raw 2352-byte Mode 1 sectors; DVD: 2048-byte sectors.
    pub sectors: Vec<Vec<u8>>,
    pub damage: HashMap<i64, Damage>,
}

impl Disc {
    /// A Mode 1 CD of `n` sectors.
    pub fn cd(n: usize, seed: u64) -> Disc {
        let mut rng = Rng::new(seed);
        let sectors = (0..n)
            .map(|l| random_sector(&mut rng, CdMode::Mode1, l as i32).to_vec())
            .collect();
        Disc {
            media: Media::Cd,
            sectors,
            damage: HashMap::new(),
        }
    }

    /// A CD of `n` audio-like sectors: random 2352-byte frames without a sync
    /// pattern, which no checker can verify.
    pub fn audio(n: usize, seed: u64) -> Disc {
        let mut rng = Rng::new(seed);
        let sectors = (0..n)
            .map(|_| {
                let mut s = vec![0u8; SECTOR_SIZE];
                rng.fill(&mut s);
                s[0] = 0x5a;
                s
            })
            .collect();
        Disc {
            media: Media::Cd,
            sectors,
            damage: HashMap::new(),
        }
    }

    /// A DVD of `n` sectors.
    pub fn dvd(n: usize, seed: u64) -> Disc {
        let mut rng = Rng::new(seed);
        let sectors = (0..n)
            .map(|_| {
                let mut s = vec![0u8; 2048];
                rng.fill(&mut s);
                s
            })
            .collect();
        Disc {
            media: Media::Dvd,
            sectors,
            damage: HashMap::new(),
        }
    }

    pub fn with(mut self, lbas: impl IntoIterator<Item = i64>, d: Damage) -> Disc {
        for l in lbas {
            self.damage.insert(l, d);
        }
        self
    }

    /// The 2048 user-data bytes of `lba`.
    pub fn user(&self, lba: i64) -> Vec<u8> {
        let s = &self.sectors[lba as usize];
        match self.media {
            Media::Dvd => s.clone(),
            Media::Cd => {
                let raw: &[u8; SECTOR_SIZE] = s.as_slice().try_into().expect("raw sector");
                user_data(raw).to_vec()
            }
        }
    }

    pub fn size(&self) -> usize {
        self.sectors.len()
    }
}

/// What the drive saw.
#[derive(Debug, Default)]
pub struct Log {
    /// Every CDB, in order.
    pub cdbs: Vec<Vec<u8>>,
    /// Read attempts per LBA.
    pub reads: HashMap<i64, u32>,
}

impl Log {
    pub fn opcodes(&self) -> Vec<u8> {
        self.cdbs.iter().map(|c| c[0]).collect()
    }

    /// `(lba, blocks)` of every READ (10) / READ (12) / READ CD, in order.
    pub fn reads(&self) -> Vec<(i64, u32)> {
        self.cdbs.iter().filter_map(|c| read_target(c)).collect()
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn read_target(c: &[u8]) -> Option<(i64, u32)> {
    match c[0] {
        0x28 => Some((
            i64::from(be32(&c[2..])),
            u32::from(u16::from_be_bytes([c[7], c[8]])),
        )),
        0xa8 => Some((i64::from(be32(&c[2..])), be32(&c[6..]))),
        0xbe => Some((
            i64::from(be32(&c[2..]) as i32),
            u32::from_be_bytes([0, c[6], c[7], c[8]]),
        )),
        _ => None,
    }
}

/// The simulated drive.
pub struct SimDrive {
    pub disc: Disc,
    /// SCSI peripheral device type (05h for MMC).
    pub device_type: u8,
    /// The drive reports and returns C2 pointers.
    pub c2: bool,
    /// Bit order of the C2 pointers it returns.
    pub c2_order: BitOrder,
    /// Page 01h RC bit.
    pub rc: bool,
    /// A disc is loaded and ready.
    pub ready: bool,
    /// INQUIRY product identification (16 bytes).
    pub product: [u8; 16],
    rng: Rng,
    pub log: Rc<RefCell<Log>>,
}

impl SimDrive {
    pub fn new(disc: Disc) -> SimDrive {
        SimDrive {
            disc,
            device_type: 0x05,
            c2: true,
            c2_order: BitOrder::MsbFirst,
            rc: false,
            ready: true,
            product: *b"SIM-BD 1234     ",
            rng: Rng::new(0x5eed),
            log: Rc::new(RefCell::new(Log::default())),
        }
    }

    /// Another drive: a different product name and damage randomness.
    pub fn named(mut self, product: &str, seed: u64) -> SimDrive {
        let mut p = [b' '; 16];
        let n = product.len().min(16);
        p[..n].copy_from_slice(&product.as_bytes()[..n]);
        self.product = p;
        self.rng = Rng::new(seed);
        self
    }

    fn profile(&self) -> u16 {
        match (self.ready, self.disc.media) {
            (false, _) => 0x0000,
            (true, Media::Cd) => 0x0008,
            (true, Media::Dvd) => 0x0011,
        }
    }

    fn configuration(&self) -> Vec<u8> {
        let cur = self.profile();
        let mut f: Vec<u8> = Vec::new();
        let mut feature = |code: u16, current: bool, data: &[u8]| {
            f.extend_from_slice(&code.to_be_bytes());
            f.push(u8::from(current) | 0x02);
            f.push(data.len() as u8);
            f.extend_from_slice(data);
        };
        let mut profiles = Vec::new();
        for p in [0x0040u16, 0x0011, 0x0010, 0x0009, 0x0008] {
            profiles.extend_from_slice(&p.to_be_bytes());
            profiles.push(u8::from(p == cur));
            profiles.push(0);
        }
        feature(0x0000, true, &profiles);
        feature(0x0001, true, &[0, 0, 0, 2, 0, 0, 0, 0]);
        let cd = self.ready && self.disc.media == Media::Cd;
        let dvd = self.ready && self.disc.media == Media::Dvd;
        feature(0x001e, cd, &[if self.c2 { 0x82 } else { 0x80 }, 0, 0, 0]);
        feature(0x001f, dvd, &[1, 0, 1, 0]);
        feature(0x0107, true, &[0x0c, 0, 0, 0]);
        feature(0x0108, true, b"SIM00042");
        let mut out = Vec::new();
        out.extend_from_slice(&((f.len() + 4) as u32).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&cur.to_be_bytes());
        out.extend_from_slice(&f);
        out
    }

    fn mode_page(&self, page: u8) -> Option<Vec<u8>> {
        let p: Vec<u8> = match page {
            0x2a => {
                let mut p = vec![0u8; 28];
                p[0] = 0x2a;
                p[1] = 26;
                p[2] = 0x3b;
                p[4] = 0x70;
                p[5] = 0x03 | if self.c2 { 0x10 } else { 0 };
                p[6] = 0x29;
                p[12..14].copy_from_slice(&1024u16.to_be_bytes());
                p
            }
            0x01 => {
                let mut p = vec![0u8; 12];
                p[0] = 0x01;
                p[1] = 10;
                p[2] = if self.rc { 0x10 } else { 0 };
                p[3] = 0x20;
                p
            }
            _ => return None,
        };
        let mut out = vec![0u8; 8];
        out[0..2].copy_from_slice(&((6 + p.len()) as u16).to_be_bytes());
        out.extend_from_slice(&p);
        Some(out)
    }

    fn last_lba(&self) -> u32 {
        self.disc.size() as u32 - 1
    }

    fn toc(&self, format: u8) -> Option<Vec<u8>> {
        let n = self.disc.size() as u32;
        let mut out = match format {
            0 => {
                let mut b = vec![0u8, 0, 1, 1];
                b.extend_from_slice(&[0, 0x14, 1, 0]);
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&[0, 0x14, 0xaa, 0]);
                b.extend_from_slice(&n.to_be_bytes());
                b
            }
            1 => {
                let mut b = vec![0u8, 0, 1, 1, 0, 0x14, 1, 0];
                b.extend_from_slice(&0u32.to_be_bytes());
                b
            }
            2 if self.disc.media == Media::Cd => {
                let msf = |lba: u32| {
                    let f = lba + 150;
                    [(f / 4500) as u8, (f / 75 % 60) as u8, (f % 75) as u8]
                };
                let mut b = vec![0u8, 0, 1, 1];
                let mut entry = |point: u8, p: [u8; 3]| {
                    b.extend_from_slice(&[1, 0x14, 0, point, 0, 0, 0, 0, p[0], p[1], p[2]]);
                };
                entry(0xa0, [1, 0, 0]);
                entry(0xa1, [1, 0, 0]);
                entry(0xa2, msf(n));
                entry(0x01, msf(0));
                b
            }
            _ => return None,
        };
        let len = (out.len() - 2) as u16;
        out[0..2].copy_from_slice(&len.to_be_bytes());
        Some(out)
    }

    fn disc_info(&self) -> Vec<u8> {
        let mut b = vec![0u8; 34];
        b[1] = 32;
        b[2] = 0x0e;
        b[3..7].copy_from_slice(&[1, 1, 1, 1]);
        b[7] = 0x20;
        b
    }

    fn track_info(&self) -> Vec<u8> {
        let mut b = vec![0u8; 48];
        b[1] = 46;
        b[2] = 1;
        b[3] = 1;
        b[5] = 0x04;
        b[6] = 0x01;
        b[24..28].copy_from_slice(&(self.disc.size() as u32).to_be_bytes());
        b
    }

    /// One sector of a read: the main channel bytes and the C2 map, or `None`
    /// for a medium error.
    fn sector(&mut self, lba: i64, raw: bool) -> Option<(Vec<u8>, C2Map)> {
        let attempt = {
            let mut log = self.log.borrow_mut();
            let n = log.reads.entry(lba).or_insert(0);
            *n += 1;
            *n
        };
        let s = self.disc.sectors.get(usize::try_from(lba).ok()?)?;
        let mut c2 = C2Map::new();
        let damage = self.disc.damage.get(&lba).copied();
        if !raw {
            return match damage {
                Some(Damage::Hard | Damage::Smeared | Damage::Garbage) => None,
                Some(Damage::Flaky(k)) if attempt <= k => None,
                _ => Some((self.disc.user(lba), c2)),
            };
        }
        let mut data = s.clone();
        match damage {
            None => {}
            Some(Damage::Hard) => return None,
            Some(Damage::Flaky(k)) if attempt <= k => return None,
            Some(Damage::Flaky(_)) => {}
            Some(Damage::Smeared) => {
                let third = SECTOR_SIZE / 3;
                let start = ((attempt - 1) % 3) as usize * third;
                for (p, b) in data.iter_mut().enumerate().skip(start).take(third) {
                    *b ^= self.rng.nonzero_byte();
                    c2.set(p);
                }
            }
            Some(Damage::Light) => {
                for p in self.rng.distinct(16..2064, 6) {
                    data[p] ^= self.rng.nonzero_byte();
                    c2.set(p);
                }
            }
            Some(Damage::Garbage) => {
                for p in self.rng.distinct(0..SECTOR_SIZE, 1500) {
                    data[p] ^= self.rng.nonzero_byte();
                }
            }
        }
        Some((data, c2))
    }

    fn c2_bytes(&self, m: &C2Map) -> Vec<u8> {
        let mut out = vec![0u8; 294];
        for pos in 0..SECTOR_SIZE {
            if m.is_set(pos) {
                out[pos / 8] |= match self.c2_order {
                    BitOrder::MsbFirst => 0x80 >> (pos % 8),
                    BitOrder::LsbFirst => 1 << (pos % 8),
                };
            }
        }
        out
    }

    fn read(
        &mut self,
        lba: i64,
        blocks: u32,
        raw: Option<ReadCdRequest>,
        buf: &mut [u8],
    ) -> MmcReply {
        if raw.is_some() && self.disc.media != Media::Cd {
            // ILLEGAL MODE FOR THIS TRACK (MMC-6 6.19: READ CD on non-CD media).
            return MmcReply::sense(KEY_ILLEGAL_REQUEST, 0x64, 0x00);
        }
        let wire = match raw {
            Some(r) => SECTOR_SIZE + r.c2.len(),
            None => 2048,
        };
        if lba < 0 || lba + i64::from(blocks) > self.disc.size() as i64 {
            return MmcReply::sense(KEY_ILLEGAL_REQUEST, 0x21, 0x00);
        }
        for k in 0..blocks as usize {
            let l = lba + k as i64;
            let Some((data, c2)) = self.sector(l, raw.is_some()) else {
                return MmcReply::Check {
                    sense: fixed_sense(KEY_MEDIUM_ERROR, 0x11, 0x00, Some(l as u32)),
                    transferred: k * wire,
                };
            };
            let out = &mut buf[k * wire..(k + 1) * wire];
            out[..data.len()].copy_from_slice(&data);
            if let Some(r) = raw {
                let c2b = if self.c2 {
                    self.c2_bytes(&c2)
                } else {
                    vec![0; 294]
                };
                match r.c2 {
                    C2Field::None => {}
                    C2Field::Flags => out[SECTOR_SIZE..].copy_from_slice(&c2b),
                    C2Field::FlagsAndBlockError => {
                        out[SECTOR_SIZE] = c2b.iter().fold(0, |a, b| a | b);
                        out[SECTOR_SIZE + 1] = 0;
                        out[SECTOR_SIZE + 2..].copy_from_slice(&c2b);
                    }
                }
            }
        }
        MmcReply::Good {
            transferred: blocks as usize * wire,
        }
    }
}

fn reply(buf: &mut [u8], data: &[u8]) -> MmcReply {
    let n = data.len().min(buf.len());
    buf[..n].copy_from_slice(&data[..n]);
    MmcReply::Good { transferred: n }
}

impl MmcDevice for SimDrive {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        self.log.borrow_mut().cdbs.push(cdb.to_vec());
        let not_ready = || MmcReply::sense(KEY_NOT_READY, 0x3a, 0x00);
        let invalid = || MmcReply::sense(KEY_ILLEGAL_REQUEST, 0x24, 0x00);
        match cdb[0] {
            0x12 if cdb[1] & 1 == 1 => invalid(),
            0x12 => {
                let mut b = vec![0u8; 36];
                b[0] = self.device_type;
                b[1] = 0x80;
                b[2] = 0x05;
                b[3] = 0x02;
                b[4] = 31;
                b[8..16].copy_from_slice(b"SIMVEND ");
                b[16..32].copy_from_slice(&self.product);
                b[32..36].copy_from_slice(b"1.00");
                reply(buf, &b)
            }
            _ if self.device_type != 0x05 => {
                panic!("command {:02x}h sent to a non-MMC device", cdb[0])
            }
            0x46 => reply(buf, &self.configuration()),
            0x5a => match self.mode_page(cdb[2] & 0x3f) {
                Some(p) => reply(buf, &p),
                None => invalid(),
            },
            0x00 if self.ready => MmcReply::Good { transferred: 0 },
            0x00 => not_ready(),
            _ if !self.ready => not_ready(),
            0x25 => {
                let mut b = self.last_lba().to_be_bytes().to_vec();
                b.extend_from_slice(&2048u32.to_be_bytes());
                reply(buf, &b)
            }
            0x51 => reply(buf, &self.disc_info()),
            0x43 => match self.toc(cdb[2] & 0x0f) {
                Some(t) => reply(buf, &t),
                None => invalid(),
            },
            0x52 => reply(buf, &self.track_info()),
            0x28 | 0xa8 => {
                let (lba, n) = read_target(cdb).expect("read");
                self.read(lba, n, None, buf)
            }
            0xbe => {
                let (lba, n) = read_target(cdb).expect("read cd");
                let req = ReadCdRequest::from_cdb(cdb).expect("allow-listed READ CD");
                assert_eq!(
                    req.main,
                    MainChannel::Raw,
                    "the reader asks for raw sectors"
                );
                self.read(lba, n, Some(req), buf)
            }
            op => panic!("unexpected command {op:02x}h"),
        }
    }
}
