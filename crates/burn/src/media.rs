// SPDX-License-Identifier: GPL-3.0-or-later
//! The medium in the drive, from its current profile (MMC-6 Table 91), and
//! the way each kind is written.
//!
//! Provenance: MMC-6 (T10/1836-D revision 2g) profile list and feature
//! descriptions; MMC-3 6.3.5 (Test Write on CD-R/RW and DVD-R/RW only).
//! Original code.

use serde::Serialize;

/// A medium kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Medium {
    CdR,
    CdRw,
    DvdMinusR,
    DvdMinusRDl,
    /// DVD-RW in sequential recording.
    DvdMinusRw,
    /// DVD-RW in restricted overwrite.
    DvdMinusRwOverwrite,
    DvdPlusR,
    DvdPlusRDl,
    DvdPlusRw,
    DvdPlusRwDl,
    DvdRam,
    BdR,
    BdRe,
    /// Read-only or unknown (profile given).
    NotWritable(u16),
    /// No medium.
    None,
}

/// How a medium is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// CD: track at once or session at once with the Write Parameters Page.
    Cd,
    /// DVD-R/-RW sequential: incremental or disc at once, Write Parameters
    /// Page.
    DvdMinusSequential,
    /// DVD+R and BD-R: sequential tracks, no Write Parameters Page.
    Sequential,
    /// Random writable after formatting.
    Random,
    /// Not writable.
    None,
}

impl Medium {
    /// The kind of profile `p` (0 means no medium).
    pub fn from_profile(p: u16) -> Medium {
        match p {
            0x0000 => Medium::None,
            0x0009 => Medium::CdR,
            0x000a => Medium::CdRw,
            0x0011 => Medium::DvdMinusR,
            0x0012 => Medium::DvdRam,
            0x0013 => Medium::DvdMinusRwOverwrite,
            0x0014 => Medium::DvdMinusRw,
            0x0015 => Medium::DvdMinusRDl,
            0x001a => Medium::DvdPlusRw,
            0x001b => Medium::DvdPlusR,
            0x002a => Medium::DvdPlusRwDl,
            0x002b => Medium::DvdPlusRDl,
            0x0041 => Medium::BdR,
            0x0043 => Medium::BdRe,
            p => Medium::NotWritable(p),
        }
    }

    /// Short name, as typed in confirmations.
    pub fn name(self) -> String {
        match self {
            Medium::CdR => "CD-R".into(),
            Medium::CdRw => "CD-RW".into(),
            Medium::DvdMinusR => "DVD-R".into(),
            Medium::DvdMinusRDl => "DVD-R-DL".into(),
            Medium::DvdMinusRw => "DVD-RW".into(),
            Medium::DvdMinusRwOverwrite => "DVD-RW-RO".into(),
            Medium::DvdPlusR => "DVD+R".into(),
            Medium::DvdPlusRDl => "DVD+R-DL".into(),
            Medium::DvdPlusRw => "DVD+RW".into(),
            Medium::DvdPlusRwDl => "DVD+RW-DL".into(),
            Medium::DvdRam => "DVD-RAM".into(),
            Medium::BdR => "BD-R".into(),
            Medium::BdRe => "BD-RE".into(),
            // Read-only and other profiles by their MMC name ("CD-ROM"),
            // reserved numbers as the number.
            Medium::NotWritable(p) => match drivesalvage_core::mmc::profile_name(p) {
                "reserved" => format!("profile-{p:04x}"),
                n => n.to_string(),
            },
            Medium::None => "none".into(),
        }
    }

    pub fn method(self) -> Method {
        match self {
            Medium::CdR | Medium::CdRw => Method::Cd,
            Medium::DvdMinusR | Medium::DvdMinusRDl | Medium::DvdMinusRw => {
                Method::DvdMinusSequential
            }
            Medium::DvdPlusR | Medium::DvdPlusRDl | Medium::BdR => Method::Sequential,
            Medium::DvdMinusRwOverwrite
            | Medium::DvdPlusRw
            | Medium::DvdPlusRwDl
            | Medium::DvdRam
            | Medium::BdRe => Method::Random,
            Medium::NotWritable(_) | Medium::None => Method::None,
        }
    }

    pub fn is_cd(self) -> bool {
        self.method() == Method::Cd
    }

    pub fn is_bd(self) -> bool {
        matches!(self, Medium::BdR | Medium::BdRe)
    }

    /// BLANK erases it (CD-RW, DVD-RW).
    pub fn blankable(self) -> bool {
        matches!(
            self,
            Medium::CdRw | Medium::DvdMinusRw | Medium::DvdMinusRwOverwrite
        )
    }

    /// FORMAT UNIT format type that prepares it for random writing.
    pub fn format_type(self) -> Option<u8> {
        match self {
            Medium::DvdPlusRw | Medium::DvdPlusRwDl => Some(0x26),
            Medium::BdRe => Some(0x30),
            Medium::DvdRam => Some(0x00),
            Medium::DvdMinusRwOverwrite => Some(0x15),
            _ => None,
        }
    }

    /// The Test Write bit is honoured (MMC-3 6.3.5).
    pub fn can_simulate(self) -> bool {
        matches!(self.method(), Method::Cd | Method::DvdMinusSequential)
    }

    /// Writes are aligned to this many blocks (ECC block / cluster).
    pub fn alignment(self) -> u64 {
        if self.is_cd() {
            1
        } else if self.is_bd() {
            32
        } else {
            16
        }
    }

    /// 1x in kB/s (CD 75 sectors of 2352 bytes, DVD 1385, BD 4495).
    pub fn one_x_kbps(self) -> u32 {
        if self.is_cd() {
            176
        } else if self.is_bd() {
            4495
        } else {
            1385
        }
    }

    /// Rewritable.
    pub fn rewritable(self) -> bool {
        self.blankable() || self.format_type().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_profiles_have_their_mmc_name() {
        // A pressed or finalized CD reports profile 0008h.
        assert_eq!(Medium::from_profile(0x0008).name(), "CD-ROM");
        assert_eq!(Medium::from_profile(0x0010).name(), "DVD-ROM");
        assert_eq!(Medium::from_profile(0x0040).name(), "BD-ROM");
        assert_eq!(Medium::from_profile(0x0042).name(), "BD-R RRM");
        assert_eq!(Medium::from_profile(0x0016).name(), "DVD-R DL layer jump");
        assert_eq!(Medium::from_profile(0x1234).name(), "profile-1234");
        assert_eq!(Medium::from_profile(0).name(), "none");
    }
}
