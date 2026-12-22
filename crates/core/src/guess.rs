// SPDX-License-Identifier: GPL-3.0-or-later
//! A *guess* at the controller family, from standard identity fields only.
//!
//! Provenance:
//! - NVMe: the Identify Controller VID/SSVID fields hold PCI vendor IDs (NVM Express
//!   Base 2.0). Vendor names and IDs below were taken from the public pci.ids database
//!   (<https://pci-ids.ucw.cz/>, as shipped in `/usr/share/misc/pci.ids`). Whether a
//!   vendor designs controllers, also uses third-party controllers, or is a brand that
//!   relabels others' controllers is general public knowledge (product reviews and
//!   vendor product pages), not taken from any firmware or tool.
//! - SATA: only a few conservative model-string patterns whose controller is widely
//!   reported in public reviews, plus the ACS-4 rotation rate (word 217).
//!
//! A guess is never authoritative: the same model string or vendor ID can cover
//! several controllers across hardware revisions. Every result carries a confidence
//! level and the basis it was derived from.

use serde::Serialize;

use crate::ata::identify::{IdentifyDevice, Rotation};
use crate::nvme::IdentifyController;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// A labelled guess. `family` is `None` when nothing could be inferred.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Guess {
    /// Always true; present so JSON consumers cannot mistake this for a fact.
    pub is_guess: bool,
    pub family: Option<String>,
    pub confidence: Confidence,
    /// What the guess was based on.
    pub basis: String,
}

impl Guess {
    fn new(family: Option<&str>, confidence: Confidence, basis: String) -> Guess {
        Guess {
            is_guess: true,
            family: family.map(str::to_string),
            confidence,
            basis,
        }
    }
}

/// How a PCI vendor relates to the controller inside its NVMe drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Designs and sells controllers to other drive makers. Drives built on its
    /// controllers commonly keep its vendor ID in VID.
    ControllerVendor,
    /// Makes drives mostly with its own controllers, but some product lines use
    /// third-party controllers under the same vendor ID.
    MostlyInHouse,
    /// A drive brand that ships controllers from several designers.
    Brand,
}

/// PCI vendor IDs from pci.ids. Only storage-relevant entries are listed.
const PCI_VENDORS: &[(u16, &str, Role)] = &[
    (0x1987, "Phison Electronics", Role::ControllerVendor),
    (0x126f, "Silicon Motion", Role::ControllerVendor),
    (0x10ec, "Realtek Semiconductor", Role::ControllerVendor),
    (0x1e4b, "MAXIO Technology", Role::ControllerVendor),
    (0x1dbe, "InnoGrit", Role::ControllerVendor),
    (0x1b4b, "Marvell Technology Group", Role::ControllerVendor),
    (0x11ab, "Marvell Technology Group", Role::ControllerVendor),
    (
        0x9d32,
        "Beijing Starblaze Technology",
        Role::ControllerVendor,
    ),
    (0xfe19, "TenaFe", Role::ControllerVendor),
    (0x1dd3, "Sage Microelectronics", Role::ControllerVendor),
    (0x144d, "Samsung Electronics", Role::MostlyInHouse),
    (0x15b7, "SanDisk / Western Digital", Role::MostlyInHouse),
    (0x1b96, "Western Digital", Role::MostlyInHouse),
    (0x101c, "Western Digital", Role::MostlyInHouse),
    (0x1344, "Micron Technology", Role::MostlyInHouse),
    (0x8086, "Intel", Role::MostlyInHouse),
    (0x1c5c, "SK hynix", Role::MostlyInHouse),
    (0x1e0f, "KIOXIA", Role::MostlyInHouse),
    (0x1179, "Toshiba", Role::MostlyInHouse),
    (0x1d78, "DERA Storage", Role::MostlyInHouse),
    (0x1e49, "Yangtze Memory Technologies", Role::Brand),
    (0x2646, "Kingston Technology", Role::Brand),
    (0x1cc1, "ADATA Technology", Role::Brand),
    (0xc0a9, "Micron/Crucial Technology", Role::Brand),
    (0x1bb1, "Seagate Technology", Role::Brand),
    (0x1b1c, "Corsair", Role::Brand),
    (0x1cfa, "Corsair Memory", Role::Brand),
    (0x1d79, "Transcend Information", Role::Brand),
    (0x1bcd, "Apacer Technology", Role::Brand),
    (0x14a4, "Lite-On Technology", Role::Brand),
    (0x1c28, "Lite-On IT / Plextor", Role::Brand),
    (0x1d97, "Shenzhen Longsys Electronics", Role::Brand),
    (0x1dee, "Biwin Storage Technology", Role::Brand),
    (0x1e95, "Solid State Storage Technology", Role::Brand),
    (0x17aa, "Lenovo", Role::Brand),
    (0x1d49, "Lenovo", Role::Brand),
];

fn vendor(id: u16) -> Option<(&'static str, Role)> {
    PCI_VENDORS
        .iter()
        .find(|(v, _, _)| *v == id)
        .map(|&(_, n, r)| (n, r))
}

/// Name of a PCI vendor ID if it is in the built-in storage subset of pci.ids.
pub fn pci_vendor_name(id: u16) -> Option<&'static str> {
    vendor(id).map(|(n, _)| n)
}

/// Guess an NVMe controller family from the PCI vendor ID in Identify Controller.
pub fn guess_nvme(id: &IdentifyController) -> Guess {
    let ssvid = match (id.ssvid != id.vid, pci_vendor_name(id.ssvid)) {
        (true, Some(n)) => format!("; subsystem vendor {:04x} ({n})", id.ssvid),
        (true, None) => format!("; subsystem vendor {:04x}", id.ssvid),
        (false, _) => String::new(),
    };
    match vendor(id.vid) {
        Some((name, Role::ControllerVendor)) => Guess::new(
            Some(&format!("{name} controller")),
            Confidence::Medium,
            format!(
                "PCI vendor ID {:04x} ({name}, a controller designer){ssvid}",
                id.vid
            ),
        ),
        Some((name, Role::MostlyInHouse)) => Guess::new(
            Some(&format!("{name} in-house controller")),
            Confidence::Low,
            format!(
                "PCI vendor ID {:04x} ({name}); this vendor mostly uses its own \
                 controllers but some product lines use third-party ones{ssvid}",
                id.vid
            ),
        ),
        Some((name, Role::Brand)) => Guess::new(
            None,
            Confidence::Low,
            format!(
                "PCI vendor ID {:04x} ({name}) is a drive brand that ships several \
                 controller families; the vendor ID does not identify the controller{ssvid}",
                id.vid
            ),
        ),
        None => Guess::new(
            None,
            Confidence::Low,
            format!(
                "PCI vendor ID {:04x} is not in the built-in table{ssvid}",
                id.vid
            ),
        ),
    }
}

/// Conservative SATA model-string patterns: (prefix, required substring, family,
/// confidence, note). Matching is case-sensitive on the trimmed model string.
const SATA_MODELS: &[(&str, &str, &str, Confidence, &str)] = &[
    (
        "Samsung SSD",
        "",
        "Samsung in-house SATA controller",
        Confidence::Medium,
        "Samsung SATA SSDs are publicly documented as using Samsung-designed controllers",
    ),
    (
        "CT",
        "MX500",
        "Silicon Motion SM2258-class controller",
        Confidence::Low,
        "widely reported in reviews of the Crucial MX500; later revisions may differ",
    ),
    (
        "KINGSTON SA400",
        "",
        "Phison PS3111 (S11) or another low-cost controller",
        Confidence::Low,
        "the Kingston A400 is publicly reported with several controllers across revisions",
    ),
];

/// Guess a SATA/ATA controller family from IDENTIFY DEVICE data.
pub fn guess_ata(id: &IdentifyDevice) -> Guess {
    if let Rotation::Rpm(rpm) = id.rotation {
        return Guess::new(
            Some("rotating hard disk (drive maker's own HDD controller)"),
            Confidence::High,
            format!("IDENTIFY word 217 reports {rpm} rpm"),
        );
    }
    for &(prefix, contains, family, confidence, note) in SATA_MODELS {
        if id.model.starts_with(prefix) && id.model.contains(contains) {
            return Guess::new(
                Some(family),
                confidence,
                format!(
                    "model string {:?} matches pattern {prefix:?}; {note}",
                    id.model
                ),
            );
        }
    }
    Guess::new(
        None,
        Confidence::Low,
        format!(
            "model string {:?} matches no built-in pattern; the SATA identity does not \
             name the controller",
            id.model
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nvme(vid: u16, ssvid: u16) -> IdentifyController {
        let mut b = vec![0u8; 4096];
        b[0..2].copy_from_slice(&vid.to_le_bytes());
        b[2..4].copy_from_slice(&ssvid.to_le_bytes());
        IdentifyController::parse(&b).unwrap()
    }

    fn ata(model: &str, rotation: u16) -> IdentifyDevice {
        let mut b = [0u8; 512];
        let mut chars: Vec<u8> = model.bytes().collect();
        chars.resize(40, b' ');
        for i in 0..20 {
            b[54 + 2 * i] = chars[2 * i + 1];
            b[55 + 2 * i] = chars[2 * i];
        }
        b[434..436].copy_from_slice(&rotation.to_le_bytes());
        IdentifyDevice::parse(&b).unwrap()
    }

    #[test]
    fn table_matches_pci_ids_subset() {
        assert_eq!(pci_vendor_name(0x1987), Some("Phison Electronics"));
        assert_eq!(pci_vendor_name(0x126f), Some("Silicon Motion"));
        assert_eq!(pci_vendor_name(0x144d), Some("Samsung Electronics"));
        assert_eq!(pci_vendor_name(0x0001), None);
        // No duplicate IDs.
        for (i, a) in PCI_VENDORS.iter().enumerate() {
            assert!(
                PCI_VENDORS[i + 1..].iter().all(|b| b.0 != a.0),
                "{:04x}",
                a.0
            );
        }
    }

    #[test]
    fn nvme_guesses_are_labelled() {
        let g = guess_nvme(&nvme(0x1987, 0x2646));
        assert!(g.is_guess);
        assert_eq!(g.family.as_deref(), Some("Phison Electronics controller"));
        assert_eq!(g.confidence, Confidence::Medium);
        assert!(g.basis.contains("Kingston"));

        let g = guess_nvme(&nvme(0x144d, 0x144d));
        assert_eq!(g.confidence, Confidence::Low);
        assert!(g.family.unwrap().contains("Samsung"));

        let g = guess_nvme(&nvme(0x2646, 0x2646));
        assert_eq!(g.family, None);

        let g = guess_nvme(&nvme(0xabcd, 0));
        assert_eq!(g.family, None);
        assert!(g.basis.contains("abcd"));
    }

    #[test]
    fn sata_guesses() {
        let g = guess_ata(&ata("Samsung SSD 870 EVO 1TB", 1));
        assert_eq!(g.confidence, Confidence::Medium);
        assert!(g.family.unwrap().contains("Samsung"));

        let g = guess_ata(&ata("CT1000MX500SSD1", 1));
        assert!(g.family.unwrap().contains("Silicon Motion"));

        let g = guess_ata(&ata("CT1000BX500SSD1", 1));
        assert_eq!(g.family, None, "BX500 is not in the table");

        let g = guess_ata(&ata("WDC WD60EFRX-68L0BN1", 5400));
        assert_eq!(g.confidence, Confidence::High);
        assert!(g.basis.contains("5400"));

        let g = guess_ata(&ata("", 0));
        assert_eq!(g.family, None);
        assert_eq!(g.confidence, Confidence::Low);
    }
}
