// SPDX-License-Identifier: GPL-3.0-or-later
//! VeraCrypt and TrueCrypt volumes: file containers, partitions, hidden
//! volumes ("the header that decrypts with this password"), the backup
//! headers at the end of the volume, PIM, the documented PRFs and cipher
//! cascades, and system encryption.
//!
//! A VeraCrypt header has no plaintext marker: the 512-byte header at the
//! volume start (hidden volume: at 64 KiB) is salt (64 bytes) plus 448
//! encrypted bytes. The password is run through each documented PRF with the
//! salt, and the header is decrypted with each documented cipher (XTS, data
//! unit 0) until the magic ("VERA", or "TRUE") and both CRC-32s match. That
//! is how the format itself is opened: one supplied password, a fixed list of
//! algorithm combinations, no guessing of the password.
//!
//! Provenance: written from the VeraCrypt documentation (veracrypt.io):
//! "VeraCrypt Volume Format Specification" (header fields and offsets, hidden
//! and backup header locations, data area at 131072, flag bits, CRC-32
//! fields), "Header Key Derivation" (PRFs, iteration counts, salt, header
//! key split across cascaded ciphers, Argon2id with a fixed 192-byte
//! output), "Personal Iterations Multiplier (PIM)" (PBKDF2 and Argon2id
//! cost formulas), "Modes of Operation" (XTS, 512-byte data units),
//! "Encryption Algorithms" and "Cascades" (which cipher encrypts first).
//! TrueCrypt's PRFs and iteration counts (RIPEMD-160 2000, or 1000 for
//! system encryption; SHA-512 and Whirlpool 1000; magic "TRUE") are from
//! the TrueCrypt 7.1a User's Guide, "Header Key Derivation". The data unit
//! numbering (counted from the start of the volume, so the first data unit
//! of a standard volume is 256) and the master key layout (primary keys of
//! all layers, then their secondary keys) were checked against volumes made
//! by the VeraCrypt 1.26 console run as a black box; no VeraCrypt or
//! TrueCrypt source code was read.

use std::io::{Read, Seek};
use std::sync::atomic::{AtomicBool, Ordering};

use zeroize::Zeroize;

use crate::cipher::{xts_decrypt, Algo, Blk, SectorCipher};
use crate::hash::{argon2, secret, Argon2Kind, HashAlg, SecretBytes};
use crate::view::{Region, RegionKind, Source, Volume};
use crate::{be32, be64, Error, Key, Options, Scheme, Unlocked};

/// Bytes of a header (salt + encrypted part).
pub const HEADER: usize = 512;
/// Where a hidden volume's header is (in the host volume).
pub const HIDDEN_OFFSET: u64 = 65536;
/// Where the data area of a standard volume starts.
pub const DATA_OFFSET: u64 = 131072;
/// System encryption: the header is in the last sector of the first track
/// (63 sectors of 512 bytes).
pub const SYSTEM_HEADER_OFFSET: u64 = 62 * 512;
/// Derived bytes enough for a 3-cipher cascade in XTS (3 x 2 x 32).
const MAX_KEY: usize = 192;

/// A header key derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Prf {
    Sha512,
    Sha256,
    Blake2s,
    Whirlpool,
    Streebog,
    /// VeraCrypt before 1.26 and TrueCrypt.
    Ripemd160,
    /// VeraCrypt 1.26.2x and later.
    Argon2id,
}

/// The PRF named `s` (`sha512`, `sha-256`, `blake2s`, `argon2id` ...).
pub fn prf_from_name(s: &str) -> Option<Prf> {
    Some(
        match s.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
            "sha512" => Prf::Sha512,
            "sha256" => Prf::Sha256,
            "blake2s" | "blake2s256" => Prf::Blake2s,
            "whirlpool" => Prf::Whirlpool,
            "streebog" | "streebog512" => Prf::Streebog,
            "ripemd160" | "rmd160" => Prf::Ripemd160,
            "argon2id" | "argon2" => Prf::Argon2id,
            _ => return None,
        },
    )
}

impl Prf {
    /// Display name.
    pub fn name(self) -> &'static str {
        match self {
            Prf::Sha512 => "HMAC-SHA-512",
            Prf::Sha256 => "HMAC-SHA-256",
            Prf::Blake2s => "HMAC-BLAKE2s-256",
            Prf::Whirlpool => "HMAC-Whirlpool",
            Prf::Streebog => "HMAC-Streebog",
            Prf::Ripemd160 => "HMAC-RIPEMD-160",
            Prf::Argon2id => "Argon2id",
        }
    }

    /// The PBKDF2 hash (`None` for Argon2id).
    pub fn hash(self) -> Option<HashAlg> {
        Some(match self {
            Prf::Sha512 => HashAlg::Sha512,
            Prf::Sha256 => HashAlg::Sha256,
            Prf::Blake2s => HashAlg::Blake2s256,
            Prf::Whirlpool => HashAlg::Whirlpool,
            Prf::Streebog => HashAlg::Streebog512,
            Prf::Ripemd160 => HashAlg::Ripemd160,
            Prf::Argon2id => return None,
        })
    }

    /// PBKDF2 iterations (VeraCrypt "Header Key Derivation" and "PIM";
    /// TrueCrypt 7.1a "Header Key Derivation").
    pub fn iterations(self, pim: u32, system: bool, truecrypt: bool) -> u64 {
        let pim = pim as u64;
        if truecrypt {
            return match (self, system) {
                (Prf::Ripemd160, false) => 2000,
                _ => 1000,
            };
        }
        let strong = matches!(self, Prf::Sha512 | Prf::Whirlpool);
        match (pim, system) {
            (0, false) if self == Prf::Ripemd160 => 655_331,
            (0, true) if self == Prf::Ripemd160 => 327_661,
            (0, true) if !strong => 200_000,
            (0, _) => 500_000,
            (p, true) if !strong => p * 2048,
            (p, _) => 15_000 + p * 1000,
        }
    }

    /// Argon2id (memory KiB, passes) for `pim` (0: the default, PIM 12).
    pub fn argon2_cost(pim: u32) -> (u64, u64) {
        let p = if pim == 0 { 12 } else { pim as u64 };
        let mib = (64 + (p - 1) * 32).min(1024);
        let t = if p <= 31 {
            3 + (p - 1) / 3
        } else {
            13 + (p - 31)
        };
        (mib * 1024, t)
    }
}

/// The PRFs VeraCrypt tries, most common first.
pub const VERACRYPT_PRFS: [Prf; 7] = [
    Prf::Sha512,
    Prf::Sha256,
    Prf::Blake2s,
    Prf::Whirlpool,
    Prf::Streebog,
    Prf::Ripemd160,
    Prf::Argon2id,
];
/// The PRFs of TrueCrypt 7.
pub const TRUECRYPT_PRFS: [Prf; 3] = [Prf::Ripemd160, Prf::Sha512, Prf::Whirlpool];

/// An encryption algorithm (single cipher or cascade), its layers in the
/// order they encrypt (the first one is applied first and keyed with the
/// first 32 bytes of each key half).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Combo {
    /// The name VeraCrypt shows.
    pub name: &'static str,
    /// Layers in encryption order.
    pub layers: &'static [Algo],
    /// Also in TrueCrypt.
    pub truecrypt: bool,
}

use Algo::{Aes, Camellia, Kuznyechik, Serpent, Twofish};

const fn combo(name: &'static str, layers: &'static [Algo], truecrypt: bool) -> Combo {
    Combo {
        name,
        layers,
        truecrypt,
    }
}

/// Every algorithm VeraCrypt offers ("Encryption Algorithms", "Cascades").
pub const COMBOS: [Combo; 15] = [
    combo("AES", &[Aes], true),
    combo("Serpent", &[Serpent], true),
    combo("Twofish", &[Twofish], true),
    combo("Camellia", &[Camellia], false),
    combo("Kuznyechik", &[Kuznyechik], false),
    combo("AES-Twofish", &[Twofish, Aes], true),
    combo("Camellia-Kuznyechik", &[Kuznyechik, Camellia], false),
    combo("Camellia-Serpent", &[Serpent, Camellia], false),
    combo("Kuznyechik-AES", &[Aes, Kuznyechik], false),
    combo("Kuznyechik-Twofish", &[Twofish, Kuznyechik], false),
    combo("Serpent-AES", &[Aes, Serpent], true),
    combo("Twofish-Serpent", &[Serpent, Twofish], true),
    combo("AES-Twofish-Serpent", &[Serpent, Twofish, Aes], true),
    combo(
        "Kuznyechik-Serpent-Camellia",
        &[Camellia, Serpent, Kuznyechik],
        false,
    ),
    combo("Serpent-Twofish-AES", &[Aes, Twofish, Serpent], true),
];

/// The keyed XTS layers of `combo` from `key` (primary keys of every layer,
/// then the secondary keys), in decryption order.
pub fn cascade(combo: &Combo, key: &[u8]) -> Result<Vec<(Blk, Blk)>, String> {
    let n = combo.layers.len();
    if key.len() < 64 * n {
        return Err("key too short for the cascade".into());
    }
    let mut v = Vec::with_capacity(n);
    for (i, &a) in combo.layers.iter().enumerate() {
        let k1 = Blk::new(a, &key[32 * i..32 * i + 32])?;
        let k2 = Blk::new(a, &key[32 * n + 32 * i..32 * n + 32 * i + 32])?;
        v.push((k1, k2));
    }
    v.reverse();
    Ok(v)
}

/// The decrypted header fields that matter.
#[derive(Debug, Clone)]
struct Fields {
    hidden_size: u64,
    scope_offset: u64,
    scope_size: u64,
    flags: u32,
    sector_size: u32,
    keys: SecretBytes,
}

/// Decrypt the 448 encrypted header bytes with `combo` keyed from `dk`, and
/// check the magic and both CRC-32s.
fn try_header(enc: &[u8], dk: &[u8], combo: &Combo, magic: &[u8; 4]) -> Option<Fields> {
    let layers = cascade(combo, dk).ok()?;
    let mut h = SecretBytes::new(enc.to_vec());
    let mut scratch = Vec::new();
    for (k1, k2) in &layers {
        xts_decrypt(k1, k2, [0; 16], &mut h, &mut scratch);
    }
    scratch.zeroize();
    // `h` is the header from offset 64: the field at header offset X is h[X-64].
    if h[0..4] != magic[..] {
        return None;
    }
    if crc32fast::hash(&h[192..448]) != be32(&h, 8) || crc32fast::hash(&h[0..188]) != be32(&h, 188)
    {
        return None;
    }
    Some(Fields {
        hidden_size: be64(&h, 28),
        scope_offset: be64(&h, 44),
        scope_size: be64(&h, 52),
        flags: be32(&h, 60),
        sector_size: be32(&h, 64),
        keys: SecretBytes::new(h[192..448].to_vec()),
    })
}

/// A header copy to try.
struct Cand {
    name: &'static str,
    salt: [u8; 64],
    enc: Vec<u8>,
}

struct Hit {
    cand: usize,
    prf: Prf,
    combo: Combo,
    fields: Fields,
}

/// What one search runs with.
struct Job<'a> {
    pw: &'a [u8],
    pim: u32,
    system: bool,
    truecrypt: bool,
    combos: &'a [Combo],
    magic: &'a [u8; 4],
    stop: &'a AtomicBool,
}

/// Derive with `prf` for `c` and try every combo, shortest key first;
/// `stop` is set by whoever finds the header first.
fn search(j: &Job, c: &Cand, ci: usize, prf: Prf) -> Result<Option<Hit>, String> {
    let mut dk: SecretBytes = secret(MAX_KEY);
    let check = |dk: &[u8], n: usize| {
        j.combos
            .iter()
            .filter(|k| k.layers.len() == n)
            .find_map(|k| try_header(&c.enc, dk, k, j.magic).map(|f| (*k, f)))
    };
    let found = match prf.hash() {
        None => {
            let (mem, t) = Prf::argon2_cost(j.pim);
            argon2(Argon2Kind::Argon2id, j.pw, &c.salt, t, mem, 1, &mut dk)?;
            (1..=3).find_map(|n| check(&dk, n))
        }
        Some(h) => {
            // PBKDF2 blocks are independent: derive 64 bytes, try the single
            // ciphers, then extend for the 2- and 3-cipher cascades.
            let iters = prf.iterations(j.pim, j.system, j.truecrypt);
            let hl = h.digest_len();
            let mut have = 0usize;
            let mut hit = None;
            for n in 1..=3 {
                if j.stop.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let need = 64 * n;
                if need > have {
                    let from = have;
                    let end = need.div_ceil(hl) * hl;
                    let mut more = secret(end - from);
                    h.pbkdf2_from(j.pw, &c.salt, iters, (from / hl) as u32 + 1, &mut more)?;
                    let take = end.min(MAX_KEY) - from;
                    dk[from..from + take].copy_from_slice(&more[..take]);
                    have = end.min(MAX_KEY);
                }
                hit = check(&dk, n);
                if hit.is_some() {
                    break;
                }
            }
            hit
        }
    };
    Ok(found.map(|(combo, fields)| {
        j.stop.store(true, Ordering::Relaxed);
        Hit {
            cand: ci,
            prf,
            combo,
            fields,
        }
    }))
}

/// Unlock a VeraCrypt (or, with [`Options::truecrypt`], TrueCrypt) volume.
pub fn unlock<R: Read + Seek>(
    src: &mut Source<R>,
    key: &Key,
    opts: &Options,
) -> Result<Volume, Error> {
    let magic: &[u8; 4] = if opts.truecrypt { b"TRUE" } else { b"VERA" };
    let pim = opts.pim.unwrap_or(0);
    if opts.truecrypt && pim != 0 {
        return Err(Error::Unsupported("TrueCrypt volumes have no PIM".into()));
    }
    let pw = key.bytes();
    if key.kind() == crate::KeyKind::KeyFile {
        return Err(Error::Unsupported(
            "VeraCrypt keyfiles (mixed into the password) are not supported; give the password"
                .into(),
        ));
    }
    if pw.len() > 128 {
        return Err(Error::WrongKey(
            "VeraCrypt passwords are at most 128 bytes".into(),
        ));
    }
    let combos: Vec<Combo> = COMBOS
        .iter()
        .copied()
        .filter(|c| !opts.truecrypt || c.truecrypt)
        .collect();
    let prfs: Vec<Prf> = if opts.truecrypt {
        TRUECRYPT_PRFS.to_vec()
    } else {
        VERACRYPT_PRFS.to_vec()
    }
    .into_iter()
    .filter(|p| opts.prf.is_none_or(|q| q == *p))
    .collect();
    if prfs.is_empty() {
        return Err(Error::Unsupported(
            "that PRF is not used by TrueCrypt".into(),
        ));
    }
    let len = src.len();
    if !opts.system && len < DATA_OFFSET + 2 * HIDDEN_OFFSET {
        return Err(Error::Damaged(format!(
            "{len} bytes is too small for a VeraCrypt or TrueCrypt volume"
        )));
    }
    // Header copies: the standard and hidden headers first, the backups at
    // the end of the volume only if neither opens.
    let phases: Vec<Vec<(&'static str, u64)>> = if opts.system {
        vec![vec![("system", SYSTEM_HEADER_OFFSET)]]
    } else {
        vec![
            vec![("standard", 0), ("hidden", HIDDEN_OFFSET)],
            vec![
                ("backup", len - 2 * HIDDEN_OFFSET),
                ("hidden backup", len - HIDDEN_OFFSET),
            ],
        ]
    };
    let mut unreadable = Vec::new();
    let mut tried_any = false;
    for phase in phases {
        let mut cands = Vec::new();
        for (name, off) in phase {
            match src.read(off, HEADER) {
                Ok(b) => {
                    let mut salt = [0u8; 64];
                    salt.copy_from_slice(&b[..64]);
                    cands.push(Cand {
                        name,
                        salt,
                        enc: b[64..].to_vec(),
                    });
                }
                Err(_) => unreadable.push(format!("{name} header (byte {off}) unreadable")),
            }
        }
        if cands.is_empty() {
            continue;
        }
        tried_any = true;
        let stop = AtomicBool::new(false);
        let job = Job {
            pw,
            pim,
            system: opts.system,
            truecrypt: opts.truecrypt,
            combos: &combos,
            magic,
            stop: &stop,
        };
        // PBKDF2 PRFs in parallel (one thread per header copy and PRF);
        // Argon2id (hundreds of MiB each) afterwards, one at a time.
        let mut hit: Option<Hit> = None;
        let mut errors = Vec::new();
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for (ci, c) in cands.iter().enumerate() {
                for &p in prfs.iter().filter(|p| p.hash().is_some()) {
                    let job = &job;
                    handles.push(s.spawn(move || search(job, c, ci, p)));
                }
            }
            for h in handles {
                match h.join() {
                    Ok(Ok(Some(x))) if hit.is_none() => hit = Some(x),
                    Ok(Err(e)) => errors.push(e),
                    _ => {}
                }
            }
        });
        if hit.is_none() && prfs.contains(&Prf::Argon2id) {
            for (ci, c) in cands.iter().enumerate() {
                match search(&job, c, ci, Prf::Argon2id) {
                    Ok(Some(x)) => {
                        hit = Some(x);
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => errors.push(e),
                }
            }
        }
        if let Some(h) = hit {
            let name = cands[h.cand].name;
            return volume(src, name, h, opts, &unreadable);
        }
        if !errors.is_empty() {
            unreadable.push(errors.join("; "));
        }
    }
    if !tried_any {
        return Err(Error::Damaged(unreadable.join("; ")));
    }
    let what = if opts.truecrypt {
        "TrueCrypt"
    } else {
        "VeraCrypt"
    };
    let mut msg = format!(
        "no {what} header decrypts with this password{} (tried once with each documented \
         PRF and cipher{})",
        if pim != 0 { " and PIM" } else { "" },
        if opts.system {
            ", as system encryption"
        } else {
            ""
        },
    );
    if !opts.truecrypt {
        msg.push_str(
            "; a TrueCrypt volume needs --truecrypt, a boot drive --system, a custom PIM --pim",
        );
    }
    if !unreadable.is_empty() {
        msg.push_str(&format!("; {}", unreadable.join("; ")));
    }
    Err(Error::WrongKey(msg))
}

fn volume<R: Read + Seek>(
    src: &mut Source<R>,
    header: &str,
    h: Hit,
    opts: &Options,
    unreadable: &[String],
) -> Result<Volume, Error> {
    let f = &h.fields;
    let n = h.combo.layers.len();
    let layers = cascade(&h.combo, &f.keys[..64 * n]).map_err(Error::Damaged)?;
    let len = src.len();
    let mut notes: Vec<String> = unreadable.to_vec();
    let system = opts.system || f.flags & 1 != 0;
    if f.scope_offset % 512 != 0 || f.scope_offset > len {
        return Err(Error::Damaged(format!(
            "implausible data area offset {}",
            f.scope_offset
        )));
    }
    let enc = (f.scope_size / 512 * 512).min(len - f.scope_offset);
    let crypt = Region {
        plain: if system { f.scope_offset } else { 0 },
        len: enc,
        kind: RegionKind::Crypt {
            src: f.scope_offset,
            iv: f.scope_offset / 512,
            iv_step: 1,
        },
    };
    let (size, regions) = if system {
        // The whole drive: the boot track and anything outside the
        // encrypted area are plain; the encrypted area is decrypted in place.
        let end = f.scope_offset + enc;
        if end < len {
            notes.push(format!(
                "only {enc} bytes of the drive are encrypted (encryption not finished?)"
            ));
        }
        let r = vec![
            Region {
                plain: 0,
                len: f.scope_offset,
                kind: RegionKind::Plain { src: 0 },
            },
            crypt,
            Region {
                plain: end,
                len: len - end,
                kind: RegionKind::Plain { src: end },
            },
        ];
        (len, r.into_iter().filter(|r| r.len > 0).collect())
    } else {
        if f.scope_size > len - f.scope_offset {
            notes.push(format!(
                "the image is shorter than the volume ({} of {} bytes)",
                len - f.scope_offset,
                f.scope_size
            ));
        }
        (enc, vec![crypt])
    };
    if header.contains("backup") {
        notes.push("the main header did not open; opened with the backup header".into());
    }
    if f.hidden_size != 0 && header == "standard" {
        notes.push(
            "this outer volume contains a hidden volume: writing to it would destroy the \
             hidden one (drivesalvage only reads)"
                .into(),
        );
    }
    if f.sector_size != 0 && f.sector_size != 512 {
        notes.push(format!("sector size {}", f.sector_size));
    }
    Ok(Volume {
        info: Unlocked {
            scheme: if opts.truecrypt {
                Scheme::TrueCrypt
            } else {
                Scheme::VeraCrypt
            },
            cipher: format!("{} (XTS)", h.combo.name),
            key_bits: 256 * n as u32,
            sector_size: 512,
            data_offset: f.scope_offset,
            size,
            header: header.to_string(),
            keyslot: None,
            kdf: Some(h.prf.name().to_string()),
            notes,
        },
        cipher: SectorCipher::XtsCascade(layers),
        unit: 512,
        size,
        regions,
    })
}
