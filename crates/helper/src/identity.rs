// SPDX-License-Identifier: GPL-3.0-or-later
//! What a bound drive is: the stable identity the helper checks before every
//! command, and which SCSI device types it accepts at all.
//!
//! Provenance: SPC-4 INQUIRY standard data and the Unit Serial Number VPD page
//! (80h), parsed with `drivesalvage-core` (the parsers the client uses);
//! peripheral device types from SPC-4 Table 49. Original code.

use drivesalvage_core::mmc::{parse_inquiry, parse_vpd_serial};
use drivesalvage_transport::helper::proto::DeviceInfo;
use drivesalvage_transport::{MmcCommand, Transport, TransportError};

/// The identity of a bound drive. Two observations must be equal in every
/// field for a command to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The SCSI generic node the helper opened.
    pub node: String,
    /// The SCSI device's sysfs path (`/sys/devices/.../H:C:T:L`).
    pub sysfs: String,
    /// SCSI peripheral device type, from sysfs and INQUIRY (they must agree).
    pub scsi_type: u8,
    pub vendor: String,
    pub product: String,
    /// Unit serial number; empty when the drive does not report one.
    pub serial: String,
}

impl Identity {
    /// "VENDOR PRODUCT" (whitespace collapsed).
    pub fn model(&self) -> String {
        drivesalvage_transport::helper::model_name(&self.vendor, &self.product)
    }

    /// For logs and messages: node, name and serial.
    pub fn label(&self) -> String {
        if self.serial.is_empty() {
            format!("{} ({})", self.node, self.model())
        } else {
            format!("{} ({}, serial {})", self.node, self.model(), self.serial)
        }
    }

    /// The wire form.
    pub fn info(&self) -> DeviceInfo {
        DeviceInfo {
            node: self.node.clone(),
            vendor: self.vendor.clone(),
            product: self.product.clone(),
            serial: self.serial.clone(),
            sysfs: self.sysfs.clone(),
        }
    }

    /// What differs between the bound identity and `now`.
    pub fn difference(&self, now: &Identity) -> String {
        let mut d = Vec::new();
        let mut cmp = |what: &str, a: &str, b: &str| {
            if a != b {
                d.push(format!("{what} {a:?} is now {b:?}"));
            }
        };
        cmp("node", &self.node, &now.node);
        cmp("sysfs path", &self.sysfs, &now.sysfs);
        cmp(
            "device type",
            &format!("{:02x}h", self.scsi_type),
            &format!("{:02x}h", now.scsi_type),
        );
        cmp("vendor", &self.vendor, &now.vendor);
        cmp("product", &self.product, &now.product);
        cmp("serial", &self.serial, &now.serial);
        d.join(", ")
    }
}

/// Why `a` and `b` would be one drive bound twice, if they would: the same
/// SCSI generic node (an `srN` and its `sgN`), the same SCSI device in sysfs
/// (also any second node with the same device number), or the same vendor,
/// product and serial number. Two bindings of one drive would keep two
/// ledgers, and their restores could undo each other in the wrong order.
pub fn same_drive(a: &Identity, b: &Identity) -> Option<&'static str> {
    if a.node == b.node {
        Some("the same SCSI generic node")
    } else if a.sysfs == b.sysfs {
        Some("the same SCSI device")
    } else if a.vendor == b.vendor && a.product == b.product && a.serial == b.serial {
        Some("the same vendor, product and serial number")
    } else {
        None
    }
}

/// Whether the helper serves a device of SCSI peripheral type `t`: optical
/// drives (05h CD/DVD, 04h write-once) only. Drive-state commands do not
/// apply to block disks; tape drives will come with tape commands.
pub fn check_type(t: u8) -> Result<(), String> {
    match t {
        0x04 | 0x05 => Ok(()),
        0x00 | 0x07 | 0x0e => Err(format!(
            "SCSI device type {t:02x}h is a block disk: refused (drive-state commands apply to \
             optical drives only)"
        )),
        0x01 => Err("SCSI device type 01h is a tape drive: not supported by the helper yet".into()),
        t => Err(format!(
            "SCSI device type {t:02x}h is not an optical drive: refused"
        )),
    }
}

/// What INQUIRY says about a drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inquired {
    pub device_type: u8,
    pub vendor: String,
    pub product: String,
    pub serial: String,
}

/// INQUIRY and the Unit Serial Number page, through `dev` (both are
/// allow-listed reads). A drive without page 80h (ILLEGAL REQUEST) has an
/// empty serial; any other failure is an error, so a transient fault never
/// looks like a different drive.
pub fn inquire<T: Transport + ?Sized>(dev: &mut T) -> Result<Inquired, String> {
    let mut buf = [0u8; 96];
    let out = dev
        .mmc_in(&MmcCommand::inquiry(96), &mut buf)
        .map_err(|e| format!("INQUIRY: {e}"))?;
    let inq = parse_inquiry(&buf[..out.transferred]).map_err(|e| format!("INQUIRY: {e}"))?;
    if inq.qualifier != 0 {
        return Err(format!(
            "INQUIRY: peripheral qualifier {} (no device connected at this unit)",
            inq.qualifier
        ));
    }
    let mut vpd = [0u8; 252];
    let serial = match dev.mmc_in(&MmcCommand::inquiry_vpd(0x80, 252), &mut vpd) {
        Ok(o) => parse_vpd_serial(&vpd[..o.transferred])
            .map_err(|e| format!("VPD page 80h: {e}"))?
            .unwrap_or_default(),
        Err(TransportError::Sense { key: 0x05, .. }) => String::new(),
        Err(e) => return Err(format!("VPD page 80h: {e}")),
    };
    Ok(Inquired {
        device_type: inq.device_type,
        vendor: inq.vendor,
        product: inq.product,
        serial,
    })
}
