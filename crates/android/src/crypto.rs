// SPDX-License-Identifier: GPL-3.0-or-later
//! Detecting Android userdata encryption (reported only, never decrypted).
//!
//! - FDE (full-disk encryption, Android 4.4-9): the whole partition is
//!   ciphertext; the `crypt_mnt_ftr` footer (magic 0xD0B5B1C4) sits in the
//!   last 16 KiB of the partition, or in a separate partition named by the
//!   fstab.
//! - FBE (file-based encryption, Android 7+; required from 10): the file
//!   system is readable, but file contents and names in encrypted
//!   directories are not; the ext4 and F2FS readers report that per file.
//! - Metadata encryption (Android 11+): the file system's own metadata is
//!   encrypted too (dm-default-key), so no file system is recognised.
//!
//! Provenance: written from source.android.com "Full-Disk Encryption"
//! (the crypto footer at the end of the partition or in a separate
//! partition, its magic and version fields, the cipher name it records),
//! "File-Based Encryption" and "Metadata encryption". Byte entropy from
//! Shannon's definition. No vold code was read.

use serde::Serialize;

use crate::bytes::{cstr, le16, le32};

/// `crypt_mnt_ftr` magic.
pub const FDE_MAGIC: u32 = 0xD0B5_B1C4;
/// Bytes at the end of the partition reserved for the footer.
pub const FDE_FOOTER_BYTES: u64 = 16 * 1024;

/// What the encryption check found.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Encryption {
    /// `fde`, `fbe`, `metadata-or-unknown`, `none`.
    pub scheme: &'static str,
    /// Plain-words explanation.
    pub detail: String,
    /// FDE footer version, when found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fde_version: Option<String>,
    /// FDE cipher name, when found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fde_cipher: Option<String>,
    /// Files and folders found encrypted (FBE), when a file system was read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted_entries: Option<u64>,
}

/// The FDE footer in `tail` (the first bytes of the last 16 KiB of a
/// partition, or of a separate footer partition): (version, cipher).
pub fn fde_footer(tail: &[u8]) -> Option<(String, String)> {
    if le32(tail, 0) != FDE_MAGIC {
        return None;
    }
    let major = le16(tail, 4);
    let minor = le16(tail, 6);
    // The cipher name follows the fixed fields (offset 36 in the documented
    // versions 1.x); shown only when it is printable.
    let name = cstr(tail, 36, 64);
    let name = if !name.is_empty() && name.bytes().all(|c| c.is_ascii_graphic()) {
        name
    } else {
        String::new()
    };
    Some((format!("{major}.{minor}"), name))
}

/// Shannon entropy of `b` in bits per byte.
pub fn entropy(b: &[u8]) -> f64 {
    if b.is_empty() {
        return 0.0;
    }
    let mut n = [0u64; 256];
    for &x in b {
        n[x as usize] += 1;
    }
    let len = b.len() as f64;
    n.iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / len;
            -p * p.log2()
        })
        .sum()
}

/// Classify a partition: `fs_encrypt` whether a recognised file system has
/// its encryption feature set (`None`: no file system recognised), `head`
/// its first bytes (at least 64 KiB for the entropy check), `tail` the
/// first bytes of its last 16 KiB.
pub fn classify(fs_encrypt: Option<bool>, head: &[u8], tail: &[u8]) -> Encryption {
    let footer = fde_footer(tail);
    match (fs_encrypt, footer) {
        (_, Some((v, c))) => Encryption {
            scheme: "fde",
            detail: format!(
                "full-disk encryption (FDE) footer v{v}{}: the whole partition is encrypted; \
                 drivesalvage does not decrypt",
                if c.is_empty() {
                    String::new()
                } else {
                    format!(", cipher {c}")
                }
            ),
            fde_version: Some(v),
            fde_cipher: (!c.is_empty()).then_some(c),
            encrypted_entries: None,
        },
        (Some(true), None) => Encryption {
            scheme: "fbe",
            detail: "file-based encryption (FBE): the file system and the unencrypted folders \
                     are readable; the contents and names of encrypted folders are not, and are \
                     listed as unknown"
                .into(),
            fde_version: None,
            fde_cipher: None,
            encrypted_entries: None,
        },
        (Some(false), None) => Encryption {
            scheme: "none",
            detail: "no encryption found".into(),
            fde_version: None,
            fde_cipher: None,
            encrypted_entries: None,
        },
        (None, None) => {
            let e = entropy(head);
            if head.len() >= 4096 && e > 7.9 {
                Encryption {
                    scheme: "metadata-or-unknown",
                    detail: format!(
                        "no file system, and the data looks random ({e:.3} bits/byte): metadata \
                         encryption (Android 11+) or FDE with its footer in another partition; \
                         not decryptable"
                    ),
                    fde_version: None,
                    fde_cipher: None,
                    encrypted_entries: None,
                }
            } else {
                Encryption {
                    scheme: "none",
                    detail: format!("no file system recognised; data entropy {e:.3} bits/byte"),
                    fde_version: None,
                    fde_cipher: None,
                    encrypted_entries: None,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzz_footer_never_panics() {
        let mut tail = vec![0u8; 512];
        tail[..4].copy_from_slice(&FDE_MAGIC.to_le_bytes());
        tail[4..6].copy_from_slice(&1u16.to_le_bytes());
        tail[6..8].copy_from_slice(&3u16.to_le_bytes());
        tail[8..12].copy_from_slice(&104u32.to_le_bytes());
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for cut in 0..tail.len() {
            let _ = classify(None, &tail[..cut], &tail[..cut]);
        }
        for _ in 0..3000 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let mut v = tail.clone();
            let p = (seed >> 16) as usize % 128;
            v[p] ^= 1 << (seed % 8);
            let _ = classify(Some(seed & 1 == 1), &v, &v);
        }
    }

    #[test]
    fn classifies() {
        let mut tail = vec![0u8; 512];
        tail[..4].copy_from_slice(&FDE_MAGIC.to_le_bytes());
        tail[4..6].copy_from_slice(&1u16.to_le_bytes());
        tail[6..8].copy_from_slice(&3u16.to_le_bytes());
        tail[36..48].copy_from_slice(b"aes-cbc-essi");
        let c = classify(None, &[0; 100], &tail);
        assert_eq!(c.scheme, "fde");
        assert_eq!(c.fde_version.as_deref(), Some("1.3"));
        assert_eq!(c.fde_cipher.as_deref(), Some("aes-cbc-essi"));
        assert_eq!(classify(Some(true), &[], &[]).scheme, "fbe");
        let mut x = 0x1234_5678u32;
        let rnd: Vec<u8> = (0..65536)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 24) as u8
            })
            .collect();
        assert_eq!(classify(None, &rnd, &[]).scheme, "metadata-or-unknown");
        assert_eq!(classify(None, &vec![0u8; 65536], &[]).scheme, "none");
    }
}
