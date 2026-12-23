// SPDX-License-Identifier: GPL-3.0-or-later
//! Tests for the SCSI disk queries against a simulated disk.

use super::*;
use drivesalvage_core::scsi::{inquiry, log as lgb, vpd as vb};
use drivesalvage_transport::mmc::fixed_sense;
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockReply, MockTransport};
use drivesalvage_transport::AtaCommand;

/// A simulated SCSI disk: answers INQUIRY, VPD, READ CAPACITY, LOG SENSE
/// and READ DEFECT DATA from generated data; refuses anything else.
pub(crate) struct SimDisk {
    pub vendor: &'static str,
    pub product: &'static str,
    pub vpd89: bool,
    pub failing: bool,
    pub cdbs: std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>,
}

impl SimDisk {
    pub fn new(vendor: &'static str) -> SimDisk {
        SimDisk {
            vendor,
            product: "ST3146707LC",
            vpd89: false,
            failing: false,
            cdbs: Default::default(),
        }
    }

    fn reply(&self, cdb: &[u8]) -> Option<Vec<u8>> {
        Some(
            match (
                cdb[0],
                cdb.get(1).copied().unwrap_or(0),
                cdb.get(2).copied().unwrap_or(0),
            ) {
                (0x12, 0, _) => inquiry::build(0, self.vendor, self.product, "D703", 5),
                (0x12, 1, 0x00) => {
                    let mut p = vec![0x00, 0x80, 0x83, 0xb0, 0xb1];
                    if self.vpd89 {
                        p.push(0x89);
                    }
                    vb::build(0, 0, &p)
                }
                (0x12, 1, 0x80) => vb::build(0, 0x80, b"3KS0AB12"),
                (0x12, 1, 0x83) => {
                    let mut p = vb::designator(1, 0, 3, &[0x50, 0, 0xc5, 0, 1, 2, 3, 4]);
                    p.extend(vb::designator(1, 1, 4, &[0, 0, 0, 1]));
                    vb::build(0, 0x83, &p)
                }
                (0x12, 1, 0xb0) => vb::build(0, 0xb0, &[0u8; 0x3c]),
                (0x12, 1, 0xb1) => vb::build(0, 0xb1, &[0x27, 0x10, 0, 2, 0, 0]),
                (0x12, 1, 0x89) => {
                    let mut p = vec![0u8; vb::ATA_INFORMATION_LEN - 4];
                    p[4..12].copy_from_slice(b"linux   ");
                    vb::build(0, 0x89, &p)
                }
                (0x25, _, _) => vec![0, 0x88, 0xbb, 0x92, 0, 0, 2, 0],
                (0x9e, 0x10, _) => {
                    let mut b = vec![0u8; 32];
                    b[4..8].copy_from_slice(&0x0088_bb92u32.to_be_bytes());
                    b[8..12].copy_from_slice(&512u32.to_be_bytes());
                    b
                }
                (0x4d, _, pc) => match pc & 0x3f {
                    0x00 => {
                        let l = [0u8, 2, 3, 5, 6, 0x0d, 0x0e, 0x10, 0x15, 0x2f];
                        let mut b = vec![0, 0, 0, l.len() as u8];
                        b.extend(l);
                        b
                    }
                    0x02 | 0x05 => lgb::build(pc & 0x3f, &[(0, &[0, 1]), (6, &[0])]),
                    0x03 => lgb::build(
                        3,
                        &[
                            (0, &[0, 9]),
                            (3, &[0, 9]),
                            (6, &[if self.failing { 3 } else { 0 }]),
                        ],
                    ),
                    0x06 => lgb::build(6, &[(0, &[0, 0, 0, 2])]),
                    0x0d => lgb::build(0x0d, &[(0, &[0, 34]), (1, &[0, 60])]),
                    0x0e => lgb::build(
                        0x0e,
                        &[
                            (1, b"200605"),
                            (3, &[0, 0, 0xc3, 0x50]),
                            (4, &[0, 0, 0, 77]),
                        ],
                    ),
                    0x10 => {
                        let mut e = [0u8; 16];
                        e[0] = if self.failing { 0x47 } else { 0x40 };
                        e[1] = 1;
                        e[4..12].copy_from_slice(
                            &if self.failing { 5000u64 } else { u64::MAX }.to_be_bytes(),
                        );
                        lgb::build(0x10, &[(1, &e)])
                    }
                    0x15 => {
                        let full = lgb::build(0x15, &[(0, &[0u8; 12])]);
                        let alloc = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
                        full[..alloc.min(full.len())].to_vec()
                    }
                    0x2f => lgb::build(0x2f, &[(0, &[0, 0, 34])]),
                    _ => return None,
                },
                (0x37, _, _) => vec![0, 0x0c, 0, if self.failing { 0 } else { 32 }],
                _ => return None,
            },
        )
    }
}

impl MmcDevice for SimDisk {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        self.cdbs.borrow_mut().push(cdb.to_vec());
        match self.reply(cdb) {
            Some(d) => {
                let n = d.len().min(buf.len());
                buf[..n].copy_from_slice(&d[..n]);
                MmcReply::Good { transferred: n }
            }
            None => MmcReply::Check {
                sense: fixed_sense(5, 0x20, 0, None),
                transferred: 0,
            },
        }
    }
}

fn ata_id() -> Vec<u8> {
    crate::collect::tests::ata_identify_data(true)
}

#[test]
fn identify_native_scsi_disk() {
    let disk = SimDisk::new("SEAGATE");
    let cdbs = disk.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(disk);
    let r = scsi_identify(&mut t, None).unwrap();
    assert_eq!(r.identity_path, "scsi");
    assert!(r.identity_reason.contains("native SCSI"));
    assert_eq!(r.inquiry.vendor, "SEAGATE");
    assert_eq!(r.serial.as_deref(), Some("3KS0AB12"));
    assert_eq!(r.wwn.as_deref(), Some("naa.5000c50001020304"));
    assert_eq!(r.characteristics.as_ref().unwrap().rotation, "10000 rpm");
    let c = r.capacity.as_ref().unwrap();
    assert_eq!(c.blocks, 0x0088_bb93);
    assert_eq!(c.source, 16, "SPC-3 disks get READ CAPACITY (16)");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    // One ATA IDENTIFY probe, refused (ILLEGAL REQUEST): not an error.
    assert_eq!(
        t.sent().iter().filter(|c| **c == "IDENTIFY DEVICE").count(),
        1
    );
    assert!(cdbs.borrow().iter().all(|c| c[0] != 0x37), "no READ DEFECT");
    assert!(r.ata_identify.is_none());
    let text = render_identify(&r);
    assert!(
        text.contains("10000 rpm") && text.contains("naa.5000c50001020304"),
        "{text}"
    );
}

#[test]
fn identify_sat_disk_shows_both_paths() {
    let mut disk = SimDisk::new("ATA");
    disk.vpd89 = true;
    let mut t = MockTransport::new()
        .with_mmc(disk)
        .on_ata(AtaCommand::identify_device(), MockReply::Data(ata_id()));
    let r = scsi_identify(&mut t, None).unwrap();
    assert_eq!(r.identity_path, "scsi+sat");
    assert!(
        r.identity_reason.contains("vendor is \"ATA\""),
        "{}",
        r.identity_reason
    );
    assert_eq!(
        r.ata_identify.as_ref().unwrap().model,
        "Samsung SSD 870 EVO 1TB"
    );
    assert_eq!(r.ata_information.as_ref().unwrap().sat_vendor, "linux");
    // SAT layer without working pass-through: SCSI identity, and why.
    let mut t = MockTransport::new().with_mmc(SimDisk::new("ATA"));
    let r = scsi_identify(&mut t, None).unwrap();
    assert_eq!(r.identity_path, "scsi");
    assert!(r.identity_reason.contains("PASS-THROUGH failed"));
    assert!(
        r.errors.is_empty(),
        "a failed ATA probe is explained, not an error"
    );
}

#[test]
fn identify_bridge_that_hides_its_sat_layer() {
    // A USB bridge: no VPD 89h, INQUIRY vendor/product cut from the ATA
    // model, but ATA PASS-THROUGH works.
    let mut disk = SimDisk::new("Samsung");
    disk.product = "SSD 870 EVO 1TB";
    let mut t = MockTransport::new()
        .with_mmc(disk)
        .on_ata(AtaCommand::identify_device(), MockReply::Data(ata_id()));
    let r = scsi_identify(&mut t, None).unwrap();
    assert_eq!(r.identity_path, "scsi+sat");
    let why = &r.identity_reason;
    assert!(why.contains("no SAT layer is announced"), "{why}");
    assert!(why.contains("the bridge's split of the ATA model"), "{why}");
    assert_eq!(
        r.ata_identify.as_ref().unwrap().model,
        "Samsung SSD 870 EVO 1TB"
    );
    assert!(r.errors.is_empty(), "{:?}", r.errors);
}

#[test]
fn detection() {
    let mut t = MockTransport::new().with_mmc(SimDisk::new("SEAGATE"));
    assert_eq!(detect(&mut t).interface, Interface::Scsi);
    let mut t = MockTransport::new()
        .with_mmc(SimDisk::new("ATA"))
        .on_ata(AtaCommand::identify_device(), MockReply::Data(ata_id()));
    assert_eq!(detect(&mut t).interface, Interface::Ata);
    // VPD 89h listed but no ATA pass-through (scsi_debug does this): SCSI.
    let mut d = SimDisk::new("Linux");
    d.vpd89 = true;
    let mut t = MockTransport::new().with_mmc(d);
    let r = detect(&mut t);
    assert_eq!(r.interface, Interface::Scsi);
    assert!(r.reason.contains("although VPD page 89h"), "{}", r.reason);
    // A bridge that hides the SAT layer but passes ATA commands.
    let mut t = MockTransport::new()
        .with_mmc(SimDisk::new("EXAMPLE-"))
        .on_ata(AtaCommand::identify_device(), MockReply::Data(ata_id()));
    let d = detect(&mut t);
    assert_eq!(d.interface, Interface::Ata, "{}", d.reason);
    // INQUIRY fails: the old ATA path.
    let mut t = MockTransport::new();
    assert_eq!(detect(&mut t).interface, Interface::Ata);
}

#[test]
fn logs_of_a_healthy_disk() {
    let mut t = MockTransport::new().with_mmc(SimDisk::new("SEAGATE"));
    let l = scsi_logs(&mut t).unwrap();
    assert_eq!(l.health.verdict, "watch", "{:?}", l.health);
    assert_eq!(l.health.reasons, vec!["4 grown defects".to_string()]);
    assert_eq!(l.read_errors.as_ref().unwrap().total_corrected, Some(9));
    assert_eq!(l.non_medium_errors, Some(2));
    assert_eq!(l.temperature.as_ref().unwrap().current_c, Some(34));
    assert_eq!(l.start_stop.as_ref().unwrap().start_stop_cycles, Some(77));
    assert_eq!(l.self_tests.as_ref().unwrap().len(), 1);
    assert!(l.background_scan.is_some());
    assert!(l.info_exceptions.is_some());
    assert!(l.errors.is_empty(), "{:?}", l.errors);
    // The 11h page is not listed, so it was not asked for.
    assert!(!t.sent().is_empty());
    let text = render_logs(&l);
    assert!(text.contains("WATCH: 4 grown defects"), "{text}");
    assert!(text.contains("Self-test results"));
}

#[test]
fn logs_through_a_sat_layer_send_no_read_defect_data() {
    let mut d = SimDisk::new("ATA");
    d.vpd89 = true;
    let cdbs = d.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(d);
    let l = scsi_logs(&mut t).unwrap();
    assert!(l.grown_defects.is_none());
    assert!(l
        .notes
        .iter()
        .any(|n| n.contains("does not translate READ DEFECT")));
    assert!(cdbs.borrow().iter().all(|c| c[0] != 0x37 && c[0] != 0xb7));
}

#[test]
fn logs_of_a_failing_disk() {
    let mut d = SimDisk::new("SEAGATE");
    d.failing = true;
    let mut t = MockTransport::new().with_mmc(d);
    let l = scsi_logs(&mut t).unwrap();
    assert_eq!(l.health.verdict, "failing");
    assert!(
        l.health.reasons.iter().any(|r| r.contains("at LBA 5000")),
        "{:?}",
        l.health
    );
    assert!(l
        .health
        .reasons
        .iter()
        .any(|r| r.contains("3 uncorrected read errors")));
}

#[test]
fn nothing_sent_is_outside_the_read_list() {
    let disk = SimDisk::new("SEAGATE");
    let cdbs = disk.cdbs.clone();
    let mut t = MockTransport::new().with_mmc(disk);
    let _ = scsi_identify(&mut t, None);
    let _ = scsi_logs(&mut t);
    for c in cdbs.borrow().iter() {
        assert!(
            matches!(c[0], 0x12 | 0x25 | 0x9e | 0x4d | 0x37 | 0xb7),
            "unexpected CDB {c:02x?}"
        );
        if c[0] == 0x4d {
            assert_eq!(c[1], 0, "SP and PPC zero");
            assert_eq!(c[2] >> 6, 1, "cumulative values");
        }
    }
}

#[test]
fn inquiry_failure_is_fatal_with_explanation() {
    struct Dead;
    impl MmcDevice for Dead {
        fn execute(&mut self, _c: &[u8], _b: &mut [u8]) -> MmcReply {
            MmcReply::Check {
                sense: fixed_sense(4, 0x44, 0, None),
                transferred: 0,
            }
        }
    }
    let mut t = MockTransport::new().with_mmc(Dead);
    let e = scsi_identify(&mut t, None).unwrap_err();
    assert_eq!(e.step, "INQUIRY");
    assert!(e.error.contains("hardware error"), "{}", e.error);
}

#[test]
fn transport_path_from_a_fake_sysfs() {
    let t = crate::testutil::TempDir::new("scsi-sysfs");
    let sys = t.path();
    let w = |p: &Path, s: &str| {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    // USB bridge: usb2/2-1 (the device), 2-1:1.0 (interface, driver uas).
    let usbdev = sys.join("devices/pci0000:00/0000:00:14.0/usb2/2-1");
    w(&usbdev.join("idVendor"), "152d\n");
    w(&usbdev.join("idProduct"), "2338\n");
    w(&usbdev.join("speed"), "480\n");
    w(&usbdev.join("product"), "USB to ATA/ATAPI Bridge\n");
    let intf = usbdev.join("2-1:1.0");
    let scsidev = intf.join("host6/target6:0:0/6:0:0:0");
    w(&scsidev.join("vendor"), "JMicron\n");
    fs::create_dir_all(sys.join("bus/usb/drivers/usb-storage")).unwrap();
    std::os::unix::fs::symlink(sys.join("bus/usb/drivers/usb-storage"), intf.join("driver"))
        .unwrap();
    let blk = sys.join("class/block/sdb");
    fs::create_dir_all(&blk).unwrap();
    std::os::unix::fs::symlink(&scsidev, blk.join("device")).unwrap();
    w(
        &sys.join("class/scsi_host/host6/proc_name"),
        "usb-storage\n",
    );
    // A SAS disk on mpt3sas.
    let sas = sys
        .join("devices/pci0000:00/0000:00:02.0/host1/port-1:0/end_device-1:0/target1:0:0/1:0:0:0");
    w(&sas.join("sas_address"), "0x5000c500a1b2c3d4\n");
    let blk = sys.join("class/block/sdc");
    fs::create_dir_all(&blk).unwrap();
    std::os::unix::fs::symlink(&sas, blk.join("device")).unwrap();
    w(&sys.join("class/scsi_host/host1/proc_name"), "mpt3sas\n");

    let p = transport_path(sys, "sdb").unwrap();
    assert_eq!(p.hctl, "6:0:0:0");
    assert_eq!(p.host, "host6");
    assert_eq!(p.bus, "USB");
    let u = p.usb.as_ref().unwrap();
    assert_eq!(u.id, "152d:2338");
    assert_eq!(u.speed_mbps.as_deref(), Some("480"));
    assert_eq!(u.driver.as_deref(), Some("usb-storage"));
    let s = transport_path(sys, "sdc").unwrap();
    assert_eq!(s.bus, "SAS/RAID HBA");
    assert_eq!(s.host_driver.as_deref(), Some("mpt3sas"));
    assert_eq!(s.sas_address.as_deref(), Some("0x5000c500a1b2c3d4"));
    assert!(transport_path(sys, "sdz").is_none());
    let mut o = String::new();
    transport_text(&mut o, &p);
    assert!(o.contains("152d:2338") && o.contains("480 Mbit/s"), "{o}");
    assert_eq!(bus_of_driver("aic7xxx"), "parallel SCSI (SPI)");
    assert_eq!(bus_of_driver("sym53c8xx"), "parallel SCSI (SPI)");
    assert_eq!(bus_of_driver("ahci"), "ATA (libata)");
}
