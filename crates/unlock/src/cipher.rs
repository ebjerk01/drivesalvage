// SPDX-License-Identifier: GPL-3.0-or-later
//! Block ciphers and the sector modes encrypted volumes use: XTS (IEEE Std
//! 1619-2007), CBC with the dm-crypt IV generators (plain, plain64, plain64be,
//! essiv:HASH, null), ECB, cipher cascades in XTS (VeraCrypt), and BitLocker's
//! offset IVs and Elephant diffuser (see [`crate::bitlocker`]).
//!
//! Provenance: original code over the RustCrypto block ciphers. XTS from IEEE
//! Std 1619-2007 and the VeraCrypt documentation page "Modes of Operation"
//! (GF(2^128) multiplication by alpha, little-endian, polynomial
//! x^128+x^7+x^2+x+1). CBC from NIST SP 800-38A. The IV generator names and
//! their meaning (plain = 32-bit little-endian sector number, plain64 = 64-bit
//! little-endian, plain64be = 64-bit big-endian, essiv = the sector number
//! encrypted with the hash of the key, null = zero IV) are from the LUKS1
//! On-Disk Format Specification 1.2.3 (cipher-mode field) and the kernel's
//! public dm-crypt documentation (Documentation/admin-guide/device-mapper/
//! dm-crypt.rst, the table format text only). Cascade order from the VeraCrypt
//! documentation page "Cascades".

use cipher::inout::InOutBuf;
use cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use zeroize::Zeroize;

use crate::hash::HashAlg;

/// A 128-bit block cipher algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algo {
    /// AES (FIPS 197).
    Aes,
    /// Serpent.
    Serpent,
    /// Twofish.
    Twofish,
    /// Camellia (RFC 3713).
    Camellia,
    /// Kuznyechik (GOST R 34.12-2015).
    Kuznyechik,
}

impl Algo {
    /// From a LUKS cipher-name / VeraCrypt name (case-insensitive).
    pub fn from_name(s: &str) -> Option<Algo> {
        match s.to_ascii_lowercase().as_str() {
            "aes" => Some(Algo::Aes),
            "serpent" => Some(Algo::Serpent),
            "twofish" => Some(Algo::Twofish),
            "camellia" => Some(Algo::Camellia),
            "kuznyechik" => Some(Algo::Kuznyechik),
            _ => None,
        }
    }

    /// Display name.
    pub fn name(self) -> &'static str {
        match self {
            Algo::Aes => "aes",
            Algo::Serpent => "serpent",
            Algo::Twofish => "twofish",
            Algo::Camellia => "camellia",
            Algo::Kuznyechik => "kuznyechik",
        }
    }
}

/// A keyed block cipher. The RustCrypto types zeroize their key schedules
/// where the crate supports it (AES); the boxed values are dropped with the
/// view.
pub enum Blk {
    Aes128(Box<aes::Aes128>),
    Aes192(Box<aes::Aes192>),
    Aes256(Box<aes::Aes256>),
    Serpent(Box<serpent::Serpent>),
    Twofish(Box<twofish::Twofish>),
    Camellia128(Box<camellia::Camellia128>),
    Camellia192(Box<camellia::Camellia192>),
    Camellia256(Box<camellia::Camellia256>),
    Kuznyechik(Box<kuznyechik::Kuznyechik>),
}

impl std::fmt::Debug for Blk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Blk(<key>)")
    }
}

fn bad_key(a: Algo, n: usize) -> String {
    format!("{} does not take a {}-bit key", a.name(), n * 8)
}

macro_rules! with_blk {
    ($self:expr, $c:ident => $e:expr) => {
        match $self {
            Blk::Aes128($c) => $e,
            Blk::Aes192($c) => $e,
            Blk::Aes256($c) => $e,
            Blk::Serpent($c) => $e,
            Blk::Twofish($c) => $e,
            Blk::Camellia128($c) => $e,
            Blk::Camellia192($c) => $e,
            Blk::Camellia256($c) => $e,
            Blk::Kuznyechik($c) => $e,
        }
    };
}

impl Blk {
    /// Key `algo` with `key`.
    pub fn new(algo: Algo, key: &[u8]) -> Result<Blk, String> {
        let n = key.len();
        let e = |_| bad_key(algo, n);
        Ok(match (algo, n) {
            (Algo::Aes, 16) => Blk::Aes128(Box::new(aes::Aes128::new_from_slice(key).map_err(e)?)),
            (Algo::Aes, 24) => Blk::Aes192(Box::new(aes::Aes192::new_from_slice(key).map_err(e)?)),
            (Algo::Aes, 32) => Blk::Aes256(Box::new(aes::Aes256::new_from_slice(key).map_err(e)?)),
            (Algo::Serpent, 16 | 24 | 32) => {
                Blk::Serpent(Box::new(serpent::Serpent::new_from_slice(key).map_err(e)?))
            }
            (Algo::Twofish, 16 | 24 | 32) => {
                Blk::Twofish(Box::new(twofish::Twofish::new_from_slice(key).map_err(e)?))
            }
            (Algo::Camellia, 16) => Blk::Camellia128(Box::new(
                camellia::Camellia128::new_from_slice(key).map_err(e)?,
            )),
            (Algo::Camellia, 24) => Blk::Camellia192(Box::new(
                camellia::Camellia192::new_from_slice(key).map_err(e)?,
            )),
            (Algo::Camellia, 32) => Blk::Camellia256(Box::new(
                camellia::Camellia256::new_from_slice(key).map_err(e)?,
            )),
            (Algo::Kuznyechik, 32) => Blk::Kuznyechik(Box::new(
                kuznyechik::Kuznyechik::new_from_slice(key).map_err(e)?,
            )),
            _ => return Err(bad_key(algo, n)),
        })
    }

    /// Encrypt whole 16-byte blocks in place (`data.len()` a multiple of 16).
    pub fn encrypt(&self, data: &mut [u8]) {
        let (blocks, _) = InOutBuf::from(data).into_chunks();
        with_blk!(self, c => c.encrypt_blocks_inout(blocks))
    }

    /// Decrypt whole 16-byte blocks in place (`data.len()` a multiple of 16).
    pub fn decrypt(&self, data: &mut [u8]) {
        let (blocks, _) = InOutBuf::from(data).into_chunks();
        with_blk!(self, c => c.decrypt_blocks_inout(blocks))
    }
}

/// Multiply an XTS tweak by alpha in GF(2^128) (little-endian byte order).
pub fn gf_double(t: &mut [u8; 16]) {
    let carry = t[15] >> 7;
    for i in (1..16).rev() {
        t[i] = (t[i] << 1) | (t[i - 1] >> 7);
    }
    t[0] = (t[0] << 1) ^ (0x87 * carry);
}

/// XTS-decrypt one data unit in place with `(data key, tweak key)` and the
/// 16-byte tweak value (before encryption). `buf.len()` is a multiple of 16.
pub fn xts_decrypt(k1: &Blk, k2: &Blk, tweak: [u8; 16], buf: &mut [u8], scratch: &mut Vec<u8>) {
    xts(k1, k2, tweak, buf, scratch, false)
}

/// XTS-encrypt one data unit in place (test volumes, header writing in tests).
pub fn xts_encrypt(k1: &Blk, k2: &Blk, tweak: [u8; 16], buf: &mut [u8], scratch: &mut Vec<u8>) {
    xts(k1, k2, tweak, buf, scratch, true)
}

fn xts(k1: &Blk, k2: &Blk, tweak: [u8; 16], buf: &mut [u8], scratch: &mut Vec<u8>, enc: bool) {
    let mut t = tweak;
    k2.encrypt(&mut t);
    scratch.clear();
    scratch.resize(buf.len(), 0);
    for ch in scratch.as_chunks_mut::<16>().0 {
        *ch = t;
        gf_double(&mut t);
    }
    xor(buf, scratch);
    if enc {
        k1.encrypt(buf);
    } else {
        k1.decrypt(buf);
    }
    xor(buf, scratch);
    t.zeroize();
}

/// `a ^= b` over the common length.
pub fn xor(a: &mut [u8], b: &[u8]) {
    for (x, y) in a.iter_mut().zip(b) {
        *x ^= y;
    }
}

/// CBC-decrypt in place with `iv`.
pub fn cbc_decrypt(k: &Blk, iv: [u8; 16], buf: &mut [u8], scratch: &mut Vec<u8>) {
    // scratch = IV || ciphertext[..len-16]: the value each block is XORed with.
    scratch.clear();
    scratch.extend_from_slice(&iv);
    scratch.extend_from_slice(&buf[..buf.len().saturating_sub(16)]);
    k.decrypt(buf);
    xor(buf, scratch);
}

/// CBC-encrypt in place with `iv` (test volumes).
pub fn cbc_encrypt(k: &Blk, iv: [u8; 16], buf: &mut [u8]) {
    let mut prev = iv;
    for ch in buf.as_chunks_mut::<16>().0 {
        xor(ch, &prev);
        k.encrypt(ch);
        prev = *ch;
    }
}

/// How a sector's IV (or XTS tweak) is made from its number.
#[derive(Debug)]
pub enum IvGen {
    /// 32-bit little-endian sector number.
    Plain,
    /// 64-bit little-endian sector number.
    Plain64,
    /// 64-bit big-endian sector number in the last 8 bytes.
    Plain64Be,
    /// The 64-bit little-endian sector number encrypted with a cipher keyed
    /// with the hash of the volume key.
    Essiv(Box<Blk>),
    /// All zero.
    Null,
}

impl IvGen {
    /// Parse `plain64`, `essiv:sha256` and the like. `algo` and `key` make the
    /// ESSIV cipher.
    pub fn parse(s: &str, algo: Algo, key: &[u8]) -> Result<IvGen, String> {
        let s = s.to_ascii_lowercase();
        Ok(match s.as_str() {
            "plain" => IvGen::Plain,
            "plain64" => IvGen::Plain64,
            "plain64be" => IvGen::Plain64Be,
            "null" => IvGen::Null,
            _ => {
                if let Some(h) = s.strip_prefix("essiv:") {
                    let h = HashAlg::from_name(h)
                        .ok_or_else(|| format!("unsupported ESSIV hash '{h}'"))?;
                    let mut salt = h.digest(key);
                    let b = Blk::new(algo, &salt);
                    salt.zeroize();
                    IvGen::Essiv(Box::new(b?))
                } else {
                    return Err(format!("unsupported IV mode '{s}'"));
                }
            }
        })
    }

    /// The IV of sector `n`.
    pub fn iv(&self, n: u64) -> [u8; 16] {
        let mut iv = [0u8; 16];
        match self {
            IvGen::Plain => iv[..4].copy_from_slice(&(n as u32).to_le_bytes()),
            IvGen::Plain64 => iv[..8].copy_from_slice(&n.to_le_bytes()),
            IvGen::Plain64Be => iv[8..].copy_from_slice(&n.to_be_bytes()),
            IvGen::Essiv(b) => {
                iv[..8].copy_from_slice(&n.to_le_bytes());
                b.encrypt(&mut iv);
            }
            IvGen::Null => {}
        }
        iv
    }
}

/// The cipher of a data area: how one data unit is decrypted given its
/// number.
#[derive(Debug)]
pub enum SectorCipher {
    /// XTS with the IV generator for the tweak.
    Xts { k1: Blk, k2: Blk, iv: IvGen },
    /// A cascade of XTS ciphers (VeraCrypt), listed in decryption order
    /// (the outermost layer first), tweak = 64-bit little-endian unit number.
    XtsCascade(Vec<(Blk, Blk)>),
    /// CBC with the IV generator.
    Cbc { k: Blk, iv: IvGen },
    /// ECB (no IV).
    Ecb(Blk),
    /// BitLocker AES-CBC: IV = AES(FVEK, 64-bit little-endian byte offset),
    /// optionally with the Elephant diffuser.
    BitLockerCbc { k: Blk, elephant: Option<Blk> },
}

impl SectorCipher {
    /// Decrypt one data unit (`buf`, a multiple of 16 bytes) whose number is
    /// `n` (the IV/tweak input).
    pub fn decrypt(&self, n: u64, buf: &mut [u8], scratch: &mut Vec<u8>) {
        match self {
            SectorCipher::Xts { k1, k2, iv } => xts_decrypt(k1, k2, iv.iv(n), buf, scratch),
            SectorCipher::XtsCascade(layers) => {
                let mut tw = [0u8; 16];
                tw[..8].copy_from_slice(&n.to_le_bytes());
                for (k1, k2) in layers {
                    xts_decrypt(k1, k2, tw, buf, scratch);
                }
            }
            SectorCipher::Cbc { k, iv } => cbc_decrypt(k, iv.iv(n), buf, scratch),
            SectorCipher::Ecb(k) => k.decrypt(buf),
            SectorCipher::BitLockerCbc { k, elephant } => {
                let mut iv = [0u8; 16];
                iv[..8].copy_from_slice(&n.to_le_bytes());
                k.encrypt(&mut iv);
                cbc_decrypt(k, iv, buf, scratch);
                if let Some(tk) = elephant {
                    crate::bitlocker::elephant_decrypt(tk, n, buf);
                }
            }
        }
    }

    /// Encrypt one data unit (test volumes only).
    pub fn encrypt(&self, n: u64, buf: &mut [u8], scratch: &mut Vec<u8>) {
        match self {
            SectorCipher::Xts { k1, k2, iv } => xts_encrypt(k1, k2, iv.iv(n), buf, scratch),
            SectorCipher::XtsCascade(layers) => {
                let mut tw = [0u8; 16];
                tw[..8].copy_from_slice(&n.to_le_bytes());
                for (k1, k2) in layers.iter().rev() {
                    xts_encrypt(k1, k2, tw, buf, scratch);
                }
            }
            SectorCipher::Cbc { k, iv } => cbc_encrypt(k, iv.iv(n), buf),
            SectorCipher::Ecb(k) => k.encrypt(buf),
            SectorCipher::BitLockerCbc { k, elephant } => {
                if let Some(tk) = elephant {
                    crate::bitlocker::elephant_encrypt(tk, n, buf);
                }
                let mut iv = [0u8; 16];
                iv[..8].copy_from_slice(&n.to_le_bytes());
                k.encrypt(&mut iv);
                cbc_encrypt(k, iv, buf);
            }
        }
    }

    /// A dm-crypt style cipher: `algo`, mode `xts-plain64`, `cbc-essiv:sha256`,
    /// `ecb` and so on, keyed with `key` (for XTS the two halves).
    pub fn dm(algo: Algo, mode: &str, key: &[u8]) -> Result<SectorCipher, String> {
        let mode_l = mode.to_ascii_lowercase();
        let (chain, ivs) = match mode_l.split_once('-') {
            Some((c, i)) => (c, i),
            None => (mode_l.as_str(), ""),
        };
        match chain {
            "xts" => {
                if key.len() % 2 != 0 || key.is_empty() {
                    return Err(format!(
                        "XTS needs an even key length, got {} bytes",
                        key.len()
                    ));
                }
                let (a, b) = key.split_at(key.len() / 2);
                let iv = IvGen::parse(if ivs.is_empty() { "plain64" } else { ivs }, algo, key)?;
                if matches!(iv, IvGen::Essiv(_)) {
                    return Err("ESSIV with XTS is not supported".into());
                }
                Ok(SectorCipher::Xts {
                    k1: Blk::new(algo, a)?,
                    k2: Blk::new(algo, b)?,
                    iv,
                })
            }
            "cbc" => Ok(SectorCipher::Cbc {
                k: Blk::new(algo, key)?,
                iv: IvGen::parse(if ivs.is_empty() { "plain" } else { ivs }, algo, key)?,
            }),
            "ecb" => Ok(SectorCipher::Ecb(Blk::new(algo, key)?)),
            _ => Err(format!("unsupported cipher mode '{mode}'")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// IEEE Std 1619-2007 Annex B, XTS-AES-128 vector 2 (key1 = 11.., key2 =
    /// 22.., data unit 0x3333333333, plaintext 44..).
    #[test]
    fn xts_aes128_ieee_vector2() {
        let k1 = Blk::new(Algo::Aes, &[0x11; 16]).unwrap();
        let k2 = Blk::new(Algo::Aes, &[0x22; 16]).unwrap();
        let mut tw = [0u8; 16];
        tw[..8].copy_from_slice(&0x3333333333u64.to_le_bytes());
        let mut buf = vec![0x44u8; 32];
        let mut s = Vec::new();
        xts_encrypt(&k1, &k2, tw, &mut buf, &mut s);
        assert_eq!(
            buf,
            hex("c454185e6a16936e39334038acef838bfb186fff7480adc4289382ecd6d394f0")
        );
        xts_decrypt(&k1, &k2, tw, &mut buf, &mut s);
        assert_eq!(buf, vec![0x44u8; 32]);
    }

    /// IEEE Std 1619-2007 vector 1: all-zero keys, unit 0, zero plaintext.
    #[test]
    fn xts_aes128_ieee_vector1() {
        let k = Blk::new(Algo::Aes, &[0; 16]).unwrap();
        let k2 = Blk::new(Algo::Aes, &[0; 16]).unwrap();
        let mut buf = vec![0u8; 32];
        let mut s = Vec::new();
        xts_encrypt(&k, &k2, [0; 16], &mut buf, &mut s);
        assert_eq!(
            buf,
            hex("917cf69ebd68b2ec9b9fe9a3eadda692cd43d2f59598ed858c02c2652fbf922e")
        );
    }

    /// NIST SP 800-38A F.2.1 CBC-AES128.
    #[test]
    fn cbc_aes128_sp800_38a() {
        let k = Blk::new(Algo::Aes, &hex("2b7e151628aed2a6abf7158809cf4f3c")).unwrap();
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&hex("000102030405060708090a0b0c0d0e0f"));
        let pt = hex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
        let mut buf = pt.clone();
        cbc_encrypt(&k, iv, &mut buf);
        assert_eq!(
            buf,
            hex("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2")
        );
        let mut s = Vec::new();
        cbc_decrypt(&k, iv, &mut buf, &mut s);
        assert_eq!(buf, pt);
    }

    #[test]
    fn every_algo_round_trips() {
        let mut s = Vec::new();
        for algo in [
            Algo::Aes,
            Algo::Serpent,
            Algo::Twofish,
            Algo::Camellia,
            Algo::Kuznyechik,
        ] {
            for mode in [
                "xts-plain64",
                "cbc-essiv:sha256",
                "cbc-plain",
                "ecb",
                "xts-plain",
            ] {
                let n = if mode.starts_with("xts") { 64 } else { 32 };
                let key: Vec<u8> = (0..n).collect();
                let c = SectorCipher::dm(algo, mode, &key).unwrap();
                let pt: Vec<u8> = (0..512u32).map(|i| (i * 7) as u8).collect();
                let mut b = pt.clone();
                c.encrypt(9, &mut b, &mut s);
                assert_ne!(b, pt);
                c.decrypt(9, &mut b, &mut s);
                assert_eq!(b, pt, "{algo:?} {mode}");
            }
        }
    }

    #[test]
    fn bad_keys_are_errors() {
        assert!(Blk::new(Algo::Aes, &[0; 17]).is_err());
        assert!(Blk::new(Algo::Kuznyechik, &[0; 16]).is_err());
        assert!(SectorCipher::dm(Algo::Aes, "xts-plain64", &[0; 33]).is_err());
        assert!(SectorCipher::dm(Algo::Aes, "ofb", &[0; 32]).is_err());
        assert!(SectorCipher::dm(Algo::Aes, "cbc-essiv:nohash", &[0; 32]).is_err());
    }
}
