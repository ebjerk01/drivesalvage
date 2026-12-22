// SPDX-License-Identifier: GPL-3.0-or-later
//! OmniDrive raw reads (M8.1): when the drive runs OmniDrive firmware, its
//! READ DISC RAW (C0h) returns whole raw sectors: CD 2352 bytes (with C2 and
//! sub-channel on request), DVD 2064 bytes (ID, IED, CPR_MAI, main data, EDC),
//! BD 2070 bytes. The command is sent ONLY when the drive is identified as
//! OmniDrive ([`special_firmware`]) and the user asked for it (`--omnidrive`).
//!
//! Provenance: the OmniDrive README (https://github.com/RibShark/OmniDrive) and
//! its public wiki page "Custom ATAPI Commands"
//! (https://github.com/RibShark/OmniDrive/wiki/Custom-ATAPI-Commands), as
//! summarised in `drivesalvage-transport::allow_ext`; ECMA-267 for the DVD sector
//! (checked by `drivesalvage-merge::dvd`). No firmware or vendor tool was
//! consulted. See docs/OMNIDRIVE.md for what the public documentation leaves
//! open and the assumptions made.

use drivesalvage_core::mmc::MediaFamily;
use drivesalvage_transport::allow_ext::{OmniDisc, OmniRead, OmniSub, VendorCommandSet};

use super::DriveReport;

/// The vendor command set a drive is known to accept: OmniDrive only when
/// [`super::special::special_firmware`] detected it by a documented read-only
/// method. With the seed database that is never, so the vendor command is
/// never sent by the CLI.
pub fn special_firmware(report: &DriveReport) -> Option<VendorCommandSet> {
    use super::special::SpecialFirmwareKind;
    super::special::special_firmware(report)
        .filter(|s| s.kind == SpecialFirmwareKind::OmniDrive)
        .map(|_| VendorCommandSet::OmniDrive)
}

/// The READ DISC RAW request for the disc in the drive: CD with C2 pointers
/// when `c2`, DVD descrambled (the drive applies the ECMA-267 scrambler), BD
/// descrambled. No sub-channel (the store keeps the main channel and C2).
pub fn request(media: MediaFamily, c2: bool) -> Result<OmniRead, String> {
    let disc = match media {
        MediaFamily::Cd => OmniDisc::Cd,
        MediaFamily::Dvd => OmniDisc::Dvd,
        MediaFamily::Bd => OmniDisc::Bd,
        m => {
            return Err(format!(
                "OmniDrive raw reads cover CD, DVD and BD media; this disc is {m:?}"
            ))
        }
    };
    Ok(OmniRead {
        disc,
        // The wiki: descrambling is not available for CD (CD sectors come
        // descrambled); DVD and BD are read descrambled.
        descramble: disc != OmniDisc::Cd,
        fua: false,
        // The wiki: C2 and sub-channel data are CD only.
        c2: c2 && disc == OmniDisc::Cd,
        sub: OmniSub::None,
    })
}

/// Checks that OmniDrive reads may be sent to this drive.
pub fn check(report: &DriveReport) -> Result<VendorCommandSet, String> {
    special_firmware(report).ok_or_else(|| {
        format!(
            "--omnidrive: the drive ({}) is not identified as running OmniDrive firmware; \
             READ DISC RAW (C0h) is a vendor command and is only sent to drives identified \
             as OmniDrive",
            report.drive_id()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_follow_the_wiki() {
        let cd = request(MediaFamily::Cd, true).unwrap();
        assert_eq!(
            (cd.descramble, cd.c2, cd.wire_len()),
            (false, true, 2352 + 294)
        );
        let dvd = request(MediaFamily::Dvd, true).unwrap();
        assert_eq!(
            (dvd.descramble, dvd.c2, dvd.wire_len()),
            (true, false, 2064)
        );
        let bd = request(MediaFamily::Bd, false).unwrap();
        assert_eq!((bd.descramble, bd.main_len()), (true, 2070));
        assert!(request(MediaFamily::HdDvd, false).is_err());
        assert!(request(MediaFamily::None, false).is_err());
    }
}
