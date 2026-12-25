// SPDX-License-Identifier: GPL-3.0-or-later
//! Hashes and key derivation: PBKDF2 (RFC 8018) with HMAC (RFC 2104) over the
//! hashes encrypted volumes name, and Argon2i/Argon2id (RFC 9106).
//!
//! Provenance: original code over the RustCrypto crates (sha1, sha2, ripemd,
//! whirlpool, streebog, blake2, hmac, pbkdf2, argon2). Hash names are the ones
//! the LUKS1 and LUKS2 on-disk format specifications and the VeraCrypt
//! documentation ("Header Key Derivation") use.

use digest::Digest;
use digest::KeyInit;
use hmac::{Hmac, Mac, SimpleHmac};
use zeroize::{Zeroize, Zeroizing};

/// Most PBKDF2 iterations accepted from a header: a damaged or hostile
/// header must not keep the program busy for hours.
pub const MAX_PBKDF2_ITERATIONS: u64 = 100_000_000;
/// Most Argon2 memory accepted from a header, KiB (LUKS2's own limit, 4 GiB).
pub const MAX_ARGON2_MEMORY_KIB: u64 = 4 * 1024 * 1024;
/// Most Argon2 passes accepted from a header.
pub const MAX_ARGON2_TIME: u64 = 10_000;

/// A hash function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HashAlg {
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Ripemd160,
    Whirlpool,
    Streebog512,
    Blake2s256,
    Blake2b512,
}

impl HashAlg {
    /// From a LUKS / VeraCrypt hash name (case-insensitive).
    pub fn from_name(s: &str) -> Option<HashAlg> {
        Some(match s.to_ascii_lowercase().replace('-', "").as_str() {
            "sha1" => HashAlg::Sha1,
            "sha224" => HashAlg::Sha224,
            "sha256" => HashAlg::Sha256,
            "sha384" => HashAlg::Sha384,
            "sha512" => HashAlg::Sha512,
            "ripemd160" | "rmd160" => HashAlg::Ripemd160,
            "whirlpool" => HashAlg::Whirlpool,
            "streebog512" | "streebog" => HashAlg::Streebog512,
            "blake2s256" | "blake2s" => HashAlg::Blake2s256,
            "blake2b512" => HashAlg::Blake2b512,
            _ => return None,
        })
    }

    /// Display name.
    pub fn name(self) -> &'static str {
        match self {
            HashAlg::Sha1 => "sha1",
            HashAlg::Sha224 => "sha224",
            HashAlg::Sha256 => "sha256",
            HashAlg::Sha384 => "sha384",
            HashAlg::Sha512 => "sha512",
            HashAlg::Ripemd160 => "ripemd160",
            HashAlg::Whirlpool => "whirlpool",
            HashAlg::Streebog512 => "streebog512",
            HashAlg::Blake2s256 => "blake2s256",
            HashAlg::Blake2b512 => "blake2b512",
        }
    }

    /// Digest length in bytes.
    pub fn digest_len(self) -> usize {
        match self {
            HashAlg::Sha1 | HashAlg::Ripemd160 => 20,
            HashAlg::Sha224 => 28,
            HashAlg::Sha256 | HashAlg::Blake2s256 => 32,
            HashAlg::Sha384 => 48,
            HashAlg::Sha512 | HashAlg::Whirlpool | HashAlg::Streebog512 | HashAlg::Blake2b512 => 64,
        }
    }

    /// The digest of `parts`, concatenated.
    pub fn digest_parts(self, parts: &[&[u8]]) -> Vec<u8> {
        fn go<D: Digest>(parts: &[&[u8]]) -> Vec<u8> {
            let mut d = D::new();
            for p in parts {
                d.update(p);
            }
            d.finalize().to_vec()
        }
        match self {
            HashAlg::Sha1 => go::<sha1::Sha1>(parts),
            HashAlg::Sha224 => go::<sha2::Sha224>(parts),
            HashAlg::Sha256 => go::<sha2::Sha256>(parts),
            HashAlg::Sha384 => go::<sha2::Sha384>(parts),
            HashAlg::Sha512 => go::<sha2::Sha512>(parts),
            HashAlg::Ripemd160 => go::<ripemd::Ripemd160>(parts),
            HashAlg::Whirlpool => go::<whirlpool::Whirlpool>(parts),
            HashAlg::Streebog512 => go::<streebog::Streebog512>(parts),
            HashAlg::Blake2s256 => go::<blake2::Blake2s256>(parts),
            HashAlg::Blake2b512 => go::<blake2::Blake2b512>(parts),
        }
    }

    /// The digest of `data`.
    pub fn digest(self, data: &[u8]) -> Vec<u8> {
        self.digest_parts(&[data])
    }

    /// PBKDF2-HMAC with this hash: `out.len()` bytes. Fails when `iterations`
    /// is zero or above [`MAX_PBKDF2_ITERATIONS`].
    pub fn pbkdf2(
        self,
        password: &[u8],
        salt: &[u8],
        iterations: u64,
        out: &mut [u8],
    ) -> Result<(), String> {
        self.pbkdf2_from(password, salt, iterations, 1, out)
    }

    /// PBKDF2-HMAC output blocks from block number `first` on (RFC 8018
    /// 5.2: block `i` is F(P, S, c, i), 1-based), so a longer key can be
    /// derived in steps without repeating the earlier blocks.
    pub fn pbkdf2_from(
        self,
        password: &[u8],
        salt: &[u8],
        iterations: u64,
        first: u32,
        out: &mut [u8],
    ) -> Result<(), String> {
        if iterations == 0 || iterations > MAX_PBKDF2_ITERATIONS {
            return Err(format!(
                "implausible PBKDF2 iteration count {iterations} (damaged header?)"
            ));
        }
        let (p, s, c) = (password, salt, iterations);
        match self {
            HashAlg::Sha1 => blocks::<Hmac<sha1::Sha1>>(p, s, c, first, out),
            HashAlg::Sha224 => blocks::<Hmac<sha2::Sha224>>(p, s, c, first, out),
            HashAlg::Sha256 => blocks::<Hmac<sha2::Sha256>>(p, s, c, first, out),
            HashAlg::Sha384 => blocks::<Hmac<sha2::Sha384>>(p, s, c, first, out),
            HashAlg::Sha512 => blocks::<Hmac<sha2::Sha512>>(p, s, c, first, out),
            HashAlg::Ripemd160 => blocks::<Hmac<ripemd::Ripemd160>>(p, s, c, first, out),
            HashAlg::Whirlpool => blocks::<Hmac<whirlpool::Whirlpool>>(p, s, c, first, out),
            HashAlg::Streebog512 => {
                blocks::<SimpleHmac<streebog::Streebog512>>(p, s, c, first, out)
            }
            HashAlg::Blake2s256 => blocks::<SimpleHmac<blake2::Blake2s256>>(p, s, c, first, out),
            HashAlg::Blake2b512 => blocks::<SimpleHmac<blake2::Blake2b512>>(p, s, c, first, out),
        }
    }
}

/// PBKDF2 (RFC 8018 5.2) over the MAC `M`, from block `first`.
fn blocks<M: Mac + KeyInit + Clone>(
    password: &[u8],
    salt: &[u8],
    iterations: u64,
    first: u32,
    out: &mut [u8],
) -> Result<(), String> {
    let prf = <M as KeyInit>::new_from_slice(password)
        .map_err(|_| "PBKDF2: the MAC rejected the password".to_string())?;
    let hlen = <M as digest::OutputSizeUser>::output_size();
    for (k, chunk) in out.chunks_mut(hlen).enumerate() {
        let index = first.wrapping_add(k as u32);
        let mut m = prf.clone();
        m.update(salt);
        m.update(&index.to_be_bytes());
        let mut u = m.finalize().into_bytes();
        let mut t = u.clone();
        for _ in 1..iterations {
            let mut m = prf.clone();
            m.update(&u);
            u = m.finalize().into_bytes();
            for (a, b) in t.iter_mut().zip(u.iter()) {
                *a ^= b;
            }
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
        t.zeroize();
        u.zeroize();
    }
    Ok(())
}

/// Which Argon2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Argon2Kind {
    Argon2i,
    Argon2id,
}

/// Argon2 version 0x13 (RFC 9106): `out.len()` bytes from `password` and
/// `salt`, with `memory_kib`, `time` passes and `lanes`.
pub fn argon2(
    kind: Argon2Kind,
    password: &[u8],
    salt: &[u8],
    time: u64,
    memory_kib: u64,
    lanes: u64,
    out: &mut [u8],
) -> Result<(), String> {
    if memory_kib > MAX_ARGON2_MEMORY_KIB || time == 0 || time > MAX_ARGON2_TIME {
        return Err(format!(
            "implausible Argon2 parameters (time {time}, memory {memory_kib} KiB; damaged header?)"
        ));
    }
    if lanes == 0 || lanes > 16 {
        return Err(format!("implausible Argon2 parallelism {lanes}"));
    }
    let params = argon2::Params::new(
        memory_kib as u32,
        time as u32,
        lanes as u32,
        Some(out.len()),
    )
    .map_err(|e| format!("Argon2 parameters rejected: {e}"))?;
    let alg = match kind {
        Argon2Kind::Argon2i => argon2::Algorithm::Argon2i,
        Argon2Kind::Argon2id => argon2::Algorithm::Argon2id,
    };
    argon2::Argon2::new(alg, argon2::Version::V0x13, params)
        .hash_password_into(password, salt, out)
        .map_err(|e| format!("Argon2 failed: {e}"))
}

/// A secret buffer, zeroed when dropped.
pub type SecretBytes = Zeroizing<Vec<u8>>;

/// A zeroed secret buffer of `n` bytes.
pub fn secret(n: usize) -> SecretBytes {
    Zeroizing::new(vec![0u8; n])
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

    /// RFC 6070 PBKDF2-HMAC-SHA1 test vector 2.
    #[test]
    fn pbkdf2_sha1_rfc6070() {
        let mut out = [0u8; 20];
        HashAlg::Sha1
            .pbkdf2(b"password", b"salt", 2, &mut out)
            .unwrap();
        assert_eq!(
            out.to_vec(),
            hex("ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957")
        );
    }

    /// RFC 6070 vector 3 (4096 iterations), and block-wise derivation equal
    /// to the whole.
    #[test]
    fn pbkdf2_blockwise() {
        let mut out = [0u8; 20];
        HashAlg::Sha1
            .pbkdf2(b"password", b"salt", 4096, &mut out)
            .unwrap();
        assert_eq!(
            out.to_vec(),
            hex("4b007901b765489abead49d926f721d065a429c1")
        );
        let mut whole = [0u8; 96];
        HashAlg::Sha256
            .pbkdf2(b"pw", b"salt", 5, &mut whole)
            .unwrap();
        let mut tail = [0u8; 32];
        HashAlg::Sha256
            .pbkdf2_from(b"pw", b"salt", 5, 3, &mut tail)
            .unwrap();
        assert_eq!(&whole[64..], &tail);
    }

    #[test]
    fn hostile_parameters_are_refused() {
        let mut out = [0u8; 32];
        assert!(HashAlg::Sha256.pbkdf2(b"x", b"salt", 0, &mut out).is_err());
        assert!(HashAlg::Sha256
            .pbkdf2(b"x", b"salt", u64::MAX, &mut out)
            .is_err());
        assert!(argon2(
            Argon2Kind::Argon2id,
            b"x",
            &[0; 16],
            1,
            1 << 40,
            1,
            &mut out
        )
        .is_err());
        assert!(argon2(Argon2Kind::Argon2id, b"x", &[0; 16], 0, 64, 1, &mut out).is_err());
    }

    #[test]
    fn every_hash_derives() {
        for h in [
            HashAlg::Sha1,
            HashAlg::Sha224,
            HashAlg::Sha256,
            HashAlg::Sha384,
            HashAlg::Sha512,
            HashAlg::Ripemd160,
            HashAlg::Whirlpool,
            HashAlg::Streebog512,
            HashAlg::Blake2s256,
            HashAlg::Blake2b512,
        ] {
            assert_eq!(HashAlg::from_name(h.name()), Some(h));
            assert_eq!(h.digest(b"abc").len(), h.digest_len());
            let mut out = [0u8; 40];
            h.pbkdf2(b"pw", b"salt", 3, &mut out).unwrap();
            assert_ne!(out, [0u8; 40]);
        }
    }

    /// RFC 9106 5.3-style smoke check: Argon2id is deterministic and differs
    /// from Argon2i.
    #[test]
    fn argon2_variants_differ() {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        argon2(Argon2Kind::Argon2id, b"pw", &[1; 16], 1, 64, 1, &mut a).unwrap();
        argon2(Argon2Kind::Argon2i, b"pw", &[1; 16], 1, 64, 1, &mut b).unwrap();
        assert_ne!(a, b);
        let mut c = [0u8; 32];
        argon2(Argon2Kind::Argon2id, b"pw", &[1; 16], 1, 64, 1, &mut c).unwrap();
        assert_eq!(a, c);
    }
}
