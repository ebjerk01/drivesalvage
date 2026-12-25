// SPDX-License-Identifier: GPL-3.0-or-later
//! Password-protected `.tibx` archives, opened with the user's password.
//!
//! From the acronis-tib-reader write-up `legacy/ARCHIVE3_ENCRYPTION.md`
//! (prose and tables), every point checked on our AES-128/192/256 samples:
//!
//! - The archive header body byte `0x0B` holds the algorithm id: 1, 2, 3 for
//!   AES-128/192/256-CBC (5, 6, 7 are the GCM variants; none seen).
//! - Header slot 7 is a tree of key records. A password record has the key
//!   `[0x01][user name]` (our samples: an empty name) and the value
//!   `[0x01][alg][log2 iterations][0][16-byte salt][wrapped key]`; the key
//!   encryption key is PBKDF2-HMAC-SHA256(password, salt, 2^n, 32 bytes) and
//!   the data key is the AES-256-CBC (zero IV, PKCS#7) decryption of the
//!   wrapped bytes.
//! - Encrypted data segments carry `SE` instead of `SG`; their stored bytes
//!   are a 16-byte IV and the CBC ciphertext (PKCS#7) of the compressed data.
//!   Encrypted tree parts use the same IV + ciphertext layout (ours).
//!
//! A record that unwraps with valid padding is then confirmed by decoding
//! encrypted metadata with it; a wrong password gets one clear error. One try
//! per record: there is no guessing.
//!
//! Provenance: the acronis-tib-reader write-up `legacy/ARCHIVE3_ENCRYPTION.md` (prose and tables only, no source code read), RFC 8018 (PBKDF2), NIST SP 800-38A (CBC), RFC 5652 section 6.3 (PKCS#7 padding); every point checked on our samples.

use drivesalvage_unlock::cipher::{cbc_decrypt, Algo, Blk};
use drivesalvage_unlock::hash::{secret, HashAlg};

use crate::Key;

/// The archive's data key, ready to decrypt.
pub struct Crypt {
    blk: Blk,
    /// Algorithm id.
    pub alg: u8,
}

impl std::fmt::Debug for Crypt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Crypt(alg {}, <key>)", self.alg)
    }
}

/// The name of an algorithm id.
pub fn alg_name(alg: u8) -> &'static str {
    match alg {
        0 => "none",
        1 => "AES-128-CBC",
        2 => "AES-192-CBC",
        3 => "AES-256-CBC",
        5 => "AES-128-GCM",
        6 => "AES-192-GCM",
        7 => "AES-256-GCM",
        _ => "unknown",
    }
}

/// Data key bytes of an algorithm id.
pub fn key_len(alg: u8) -> Option<usize> {
    match alg {
        1 | 5 => Some(16),
        2 | 6 => Some(24),
        3 | 7 => Some(32),
        _ => None,
    }
}

/// A password key record, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswordRecord {
    /// User name (often empty).
    pub user: String,
    /// Algorithm id.
    pub alg: u8,
    /// log2 of the PBKDF2 iteration count.
    pub iter_log2: u8,
    /// Salt.
    pub salt: [u8; 16],
    /// Wrapped data key.
    pub wrapped: Vec<u8>,
}

impl PasswordRecord {
    /// From a key-tree cell; `None` for other record kinds.
    pub fn parse(key: &[u8], val: &[u8]) -> Option<Result<PasswordRecord, String>> {
        if key.first() != Some(&1) {
            return None;
        }
        let user = String::from_utf8_lossy(&key[1..]).into_owned();
        Some((|| {
            if val.len() < 20 + 16 || val[0] != 1 {
                return Err("password key record too short or of an unknown kind".to_string());
            }
            let alg = val[1];
            let n = key_len(alg).ok_or_else(|| format!("unknown algorithm id {alg}"))?;
            let it = val[2];
            if !(10..=24).contains(&it) {
                return Err(format!("implausible PBKDF2 iteration exponent {it}"));
            }
            let wrapped = val[20..].to_vec();
            if wrapped.len() % 16 != 0 || wrapped.len() < n {
                return Err("wrapped key of a wrong length".to_string());
            }
            let mut salt = [0u8; 16];
            salt.copy_from_slice(&val[4..20]);
            Ok(PasswordRecord {
                user,
                alg,
                iter_log2: it,
                salt,
                wrapped,
            })
        })())
    }

    /// Unwrap the data key with `key`; `None` when the padding is wrong (a
    /// wrong password, almost always).
    pub fn unwrap(&self, key: &Key) -> Result<Option<Crypt>, String> {
        let mut kek = secret(32);
        HashAlg::Sha256.pbkdf2(key.expose(), &self.salt, 1u64 << self.iter_log2, &mut kek)?;
        let k = Blk::new(Algo::Aes, &kek)?;
        let mut buf = secret(self.wrapped.len());
        buf.copy_from_slice(&self.wrapped);
        let mut scratch = Vec::new();
        cbc_decrypt(&k, [0u8; 16], &mut buf, &mut scratch);
        let Some(plain) = strip_pkcs7(&buf) else {
            return Ok(None);
        };
        let n = key_len(self.alg).unwrap_or(0);
        if plain.len() != n {
            return Ok(None);
        }
        Ok(Some(Crypt {
            blk: Blk::new(Algo::Aes, plain)?,
            alg: self.alg,
        }))
    }
}

fn strip_pkcs7(b: &[u8]) -> Option<&[u8]> {
    let &p = b.last()?;
    if p == 0 || p > 16 || usize::from(p) > b.len() {
        return None;
    }
    if b[b.len() - usize::from(p)..].iter().all(|&x| x == p) {
        Some(&b[..b.len() - usize::from(p)])
    } else {
        None
    }
}

impl Crypt {
    /// Decrypt `IV || ciphertext` (CBC) and strip the PKCS#7 padding.
    pub fn decrypt_cbc_padded(&self, data: &[u8]) -> Result<Vec<u8>, String> {
        if self.alg >= 5 {
            return Err(format!(
                "{} data is not supported yet (no sample to check it against)",
                alg_name(self.alg)
            ));
        }
        if data.len() < 32 || data.len() % 16 != 0 {
            return Err("encrypted data of a wrong length".into());
        }
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&data[..16]);
        let mut buf = data[16..].to_vec();
        let mut scratch = Vec::new();
        cbc_decrypt(&self.blk, iv, &mut buf, &mut scratch);
        let n = strip_pkcs7(&buf)
            .ok_or("decryption gave bad padding (damaged data or a wrong key)")?
            .len();
        buf.truncate(n);
        Ok(buf)
    }
}

/// Encryption for synthetic test archives (`testkit`).
#[doc(hidden)]
pub mod testenc {
    use super::*;
    use drivesalvage_unlock::cipher::cbc_encrypt;

    /// `IV || CBC(PKCS#7(data))`.
    pub fn seal(key: &[u8], iv: [u8; 16], data: &[u8]) -> Vec<u8> {
        let k = Blk::new(Algo::Aes, key).unwrap();
        let p = 16 - data.len() % 16;
        let mut buf = data.to_vec();
        buf.extend(std::iter::repeat_n(p as u8, p));
        cbc_encrypt(&k, iv, &mut buf);
        let mut out = iv.to_vec();
        out.extend_from_slice(&buf);
        out
    }

    /// A password key record value wrapping `data_key`.
    pub fn record(alg: u8, password: &[u8], salt: [u8; 16], data_key: &[u8]) -> Vec<u8> {
        let mut kek = [0u8; 32];
        HashAlg::Sha256
            .pbkdf2(password, &salt, 1 << 10, &mut kek)
            .unwrap();
        let sealed = seal(&kek, [0u8; 16], data_key);
        let mut v = vec![1, alg, 10, 0];
        v.extend_from_slice(&salt);
        v.extend_from_slice(&sealed[16..]);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_unwrap_and_wrong_password() {
        let dk = [7u8; 32];
        let v = testenc::record(3, b"secret", [9u8; 16], &dk);
        let r = PasswordRecord::parse(&[1], &v).unwrap().unwrap();
        assert_eq!(r.alg, 3);
        let c = r.unwrap(&Key::password(b"secret".to_vec())).unwrap();
        let c = c.expect("right password unwraps");
        let sealed = testenc::seal(&dk, [3u8; 16], b"hello");
        assert_eq!(c.decrypt_cbc_padded(&sealed).unwrap(), b"hello");
        // A wrong password: bad padding or a wrong length, almost surely.
        let bad = r.unwrap(&Key::password(b"Secret".to_vec())).unwrap();
        assert!(bad.is_none());
        assert!(PasswordRecord::parse(&[2], &v).is_none());
        assert!(PasswordRecord::parse(&[1], &v[..10]).unwrap().is_err());
    }
}
