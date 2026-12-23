// SPDX-License-Identifier: GPL-3.0-or-later
//! Android partition naming on GPT disks (eMMC / UFS dumps): what each
//! well-known partition holds, and the A/B slot pairs (`boot_a` /
//! `boot_b`).
//!
//! Provenance: written from source.android.com ("Partitions overview",
//! "A/B (seamless) system updates" for the `_a` / `_b` suffixes, "Dynamic
//! partitions", "Boot image header", "Vendor boot partitions", "Verified
//! Boot", "Metadata encryption") and, for the SoC vendor partitions, from
//! public descriptions of Qualcomm and MediaTek eMMC layouts in device
//! documentation and recovery guides. Names are matched, never trusted:
//! the content of each partition is recognised separately.

use serde::Serialize;

/// What a partition name means on Android.
pub fn role(base: &str) -> Option<&'static str> {
    let b = base.to_ascii_lowercase();
    Some(match b.as_str() {
        "boot" => "kernel and (before Android 13) generic ramdisk",
        "init_boot" => "generic ramdisk (Android 13+)",
        "vendor_boot" => "vendor ramdisk, DTB and kernel command line",
        "recovery" => "recovery kernel and ramdisk",
        "system" => "Android system image",
        "system_ext" => "system extensions",
        "product" => "product-specific apps and files",
        "vendor" => "vendor (SoC/device) binaries",
        "odm" => "ODM customisations",
        "vendor_dlkm" | "odm_dlkm" | "system_dlkm" => "loadable kernel modules",
        "super" => "dynamic partitions (system, vendor, product, ... inside)",
        "userdata" | "data" => "user data: apps, settings, photos (usually encrypted)",
        "metadata" => "metadata encryption keys and OTA state",
        "cache" => "cache and OTA packages (older devices)",
        "misc" => "bootloader messages and A/B boot control",
        "vbmeta" | "vbmeta_system" | "vbmeta_vendor" => "Verified Boot metadata (AVB)",
        "dtbo" => "device tree overlays",
        "dtb" => "device tree blobs",
        "persist" => "calibration and DRM data kept across resets",
        "frp" | "persistent" | "config" => "factory reset protection",
        "modem" | "radio" | "md1img" | "apnhlos" | "mdm1m9kefs1" => "baseband (modem) firmware",
        "modemst1" | "modemst2" | "fsg" | "fsc" | "efs" | "nvram" | "nvdata" | "nvcfg"
        | "protect1" | "protect2" | "protect_f" | "protect_s" => {
            "radio calibration and identity (IMEI): back it up, never overwrite"
        }
        "xbl" | "xbl_config" | "abl" | "aboot" | "sbl1" | "sbl" | "hyp" | "tz" | "rpm" | "pmic"
        | "keymaster" | "cmnlib" | "cmnlib64" | "devcfg" | "qupfw" | "uefisecapp" | "aop"
        | "imagefv" | "shrm" | "cpucp" => "Qualcomm boot chain / TrustZone firmware",
        "preloader" | "lk" | "lk2" | "tee1" | "tee2" | "tee" | "spmfw" | "scp" | "sspm" | "gz"
        | "mcupm" | "dpm" | "pi_img" | "audio_dsp" | "gpueb" | "vcp" => {
            "MediaTek boot chain / TrustZone firmware"
        }
        "seccfg" | "proinfo" | "para" | "expdb" | "otp" | "devinfo" | "ddr" | "ssd" => {
            "bootloader state and device configuration"
        }
        "logo" | "splash" => "boot logo",
        "bluetooth" | "dsp" | "adsp" | "cdsp" | "wlan" | "venus" => "co-processor firmware",
        "keystore" | "secdata" | "limits" | "storsec" | "fsc_bak" => "security state",
        _ => return None,
    })
}

/// The base name and slot of a partition name: `boot_a` -> (`boot`, `a`).
pub fn split_slot(name: &str) -> (&str, Option<char>) {
    if let Some(b) = name.strip_suffix("_a") {
        return (b, Some('a'));
    }
    if let Some(b) = name.strip_suffix("_b") {
        return (b, Some('b'));
    }
    (name, None)
}

/// One named partition, with its Android meaning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Named {
    /// Partition name.
    pub name: String,
    /// Name without the slot suffix.
    pub base: String,
    /// Slot letter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<char>,
    /// What partitions of this name hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
}

/// The Android view of a partition list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Layout {
    /// Looks like an Android device (some well-known names present).
    pub android: bool,
    /// A/B device (partitions with both slots).
    pub ab: bool,
    /// Base names present in both slots.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pairs: Vec<String>,
    /// Base names present in only one slot.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unpaired: Vec<String>,
    /// Every name, interpreted.
    pub partitions: Vec<Named>,
}

/// Interpret partition names.
pub fn layout<'a>(names: impl IntoIterator<Item = &'a str>) -> Layout {
    let mut l = Layout::default();
    let mut slots: std::collections::BTreeMap<String, (bool, bool)> = Default::default();
    let mut known = 0;
    for n in names {
        let (base, slot) = split_slot(n);
        let r = role(base);
        if matches!(
            base.to_ascii_lowercase().as_str(),
            "boot" | "system" | "userdata" | "vendor" | "super" | "vbmeta" | "recovery" | "misc"
        ) {
            known += 1;
        }
        if let Some(s) = slot {
            let e = slots.entry(base.to_string()).or_default();
            if s == 'a' {
                e.0 = true;
            } else {
                e.1 = true;
            }
        }
        l.partitions.push(Named {
            name: n.to_string(),
            base: base.to_string(),
            slot,
            role: r,
        });
    }
    for (b, (a, bb)) in slots {
        if a && bb {
            l.pairs.push(b);
        } else {
            l.unpaired.push(b);
        }
    }
    l.ab = !l.pairs.is_empty();
    l.android = known >= 2;
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_names_never_panic() {
        let names = [
            "",
            "_",
            "_a",
            "_b",
            "a_",
            "é_a",
            "boot__a",
            "\u{0}",
            "x_ä",
            "super_a_b",
        ];
        let l = layout(names);
        assert_eq!(l.partitions.len(), names.len());
        for n in names {
            let _ = role(split_slot(n).0);
        }
    }

    #[test]
    fn pairs_slots() {
        let l = layout([
            "boot_a", "boot_b", "super", "userdata", "vbmeta_a", "vbmeta_b", "xbl_a", "misc",
        ]);
        assert!(l.android);
        assert!(l.ab);
        assert_eq!(l.pairs, vec!["boot", "vbmeta"]);
        assert_eq!(l.unpaired, vec!["xbl"]);
        assert_eq!(l.partitions[0].role, role("boot"));
        assert!(!layout(["EFI system", "Linux"]).android);
    }
}
