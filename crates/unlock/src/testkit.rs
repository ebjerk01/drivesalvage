// SPDX-License-Identifier: GPL-3.0-or-later
//! Test volumes for this crate's tests and the CLI's: LUKS1, LUKS2, VeraCrypt
//! and BitLocker volumes written here from the same public format documents
//! the readers were written from (see each reader's provenance), with small
//! key derivation costs. Not for real use: the "random" bytes are a fixed
//! pseudo-random sequence.
//!
//! Provenance: original code; layouts from the LUKS1 1.2.3 and LUKS2 on-disk
//! format specifications, the VeraCrypt volume format documentation and the
//! BitLocker documentation cited in [`crate::bitlocker`].

#![doc(hidden)]

use std::io::{Cursor, Read, Seek, SeekFrom};

use base64::Engine as _;
use drivesalvage_discfs::{BadRanges, ByteRange};

use crate::cipher::{self, Algo, SectorCipher};
use crate::hash::HashAlg;
use crate::luks::{diffuse, MAGIC, MAGIC2};
use crate::{Source, View};

/// Deterministic pseudo-random bytes.
pub fn rand_bytes(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// LUKS anti-forensic split (LUKS1 spec 2.4).
pub fn af_split(mk: &[u8], stripes: usize, h: HashAlg, seed: u64) -> Vec<u8> {
    let kl = mk.len();
    let mut out = rand_bytes(seed, kl * stripes);
    let mut d = vec![0u8; kl];
    for i in 0..stripes - 1 {
        cipher::xor(&mut d, &out[i * kl..(i + 1) * kl]);
        diffuse(&mut d, h);
    }
    cipher::xor(&mut d, mk);
    out[(stripes - 1) * kl..].copy_from_slice(&d);
    out
}

/// Encrypt `unit`-byte sectors; IVs count 512-byte sectors from `first_iv`.
pub fn encrypt_sectors(c: &SectorCipher, data: &mut [u8], unit: usize, first_iv: u64) {
    let mut s = Vec::new();
    for (i, ch) in data.chunks_mut(unit).enumerate() {
        c.encrypt(first_iv + (i * unit / 512) as u64, ch, &mut s);
    }
}

/// The plaintext the test volumes carry.
pub fn payload(n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| ((i / 512) as u8).wrapping_mul(31) ^ (i as u8))
        .collect()
}

pub struct Luks1Spec<'a> {
    pub cipher: &'a str,
    pub mode: &'a str,
    pub hash: &'a str,
    pub key_bytes: usize,
    pub stripes: usize,
    pub passwords: &'a [&'a [u8]],
    pub data: &'a [u8],
}

/// A LUKS1 volume (LUKS1 spec 1.2.3 layout).
pub fn luks1(s: &Luks1Spec) -> Vec<u8> {
    let h = HashAlg::from_name(s.hash).unwrap();
    let algo = Algo::from_name(s.cipher).unwrap();
    let mk = rand_bytes(1, s.key_bytes);
    let km_sectors = (s.key_bytes * s.stripes).div_ceil(512).div_ceil(8) * 8;
    let payload_off = 8 + 8 * km_sectors;
    let mut img = vec![0u8; payload_off * 512];
    img[..6].copy_from_slice(&MAGIC);
    img[6..8].copy_from_slice(&1u16.to_be_bytes());
    img[8..8 + s.cipher.len()].copy_from_slice(s.cipher.as_bytes());
    img[40..40 + s.mode.len()].copy_from_slice(s.mode.as_bytes());
    img[72..72 + s.hash.len()].copy_from_slice(s.hash.as_bytes());
    img[104..108].copy_from_slice(&(payload_off as u32).to_be_bytes());
    img[108..112].copy_from_slice(&(s.key_bytes as u32).to_be_bytes());
    let mk_salt = rand_bytes(2, 32);
    let mut dg = [0u8; 20];
    h.pbkdf2(&mk, &mk_salt, 10, &mut dg).unwrap();
    img[112..132].copy_from_slice(&dg);
    img[132..164].copy_from_slice(&mk_salt);
    img[164..168].copy_from_slice(&10u32.to_be_bytes());
    img[168..172].copy_from_slice(b"uuid");
    for i in 0..8 {
        let o = 208 + i * 48;
        let km = 8 + i * km_sectors;
        img[o + 40..o + 44].copy_from_slice(&(km as u32).to_be_bytes());
        img[o + 44..o + 48].copy_from_slice(&(s.stripes as u32).to_be_bytes());
        let Some(pw) = s.passwords.get(i) else {
            img[o..o + 4].copy_from_slice(&0xDEADu32.to_be_bytes());
            continue;
        };
        img[o..o + 4].copy_from_slice(&0x00AC_71F3u32.to_be_bytes());
        img[o + 4..o + 8].copy_from_slice(&7u32.to_be_bytes());
        let salt = rand_bytes(10 + i as u64, 32);
        img[o + 8..o + 40].copy_from_slice(&salt);
        let mut dk = vec![0u8; s.key_bytes];
        h.pbkdf2(pw, &salt, 7, &mut dk).unwrap();
        let mut mat = af_split(&mk, s.stripes, h, 20 + i as u64);
        mat.resize(mat.len().div_ceil(512) * 512, 0);
        let c = SectorCipher::dm(algo, s.mode, &dk).unwrap();
        encrypt_sectors(&c, &mut mat, 512, 0);
        img[km * 512..km * 512 + mat.len()].copy_from_slice(&mat);
    }
    let mut data = s.data.to_vec();
    let c = SectorCipher::dm(algo, s.mode, &mk).unwrap();
    encrypt_sectors(&c, &mut data, 512, 0);
    img.extend_from_slice(&data);
    img
}

pub struct Luks2Spec<'a> {
    pub encryption: &'a str,
    pub key_bytes: usize,
    pub kdf: serde_json::Value,
    pub passwords: &'a [&'a [u8]],
    pub sector_size: usize,
    pub data: &'a [u8],
}

pub const L2_HDR: usize = 0x4000;
pub const L2_AREA: usize = 0x8000;

pub fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// A LUKS2 volume (LUKS2 spec layout): 16 KiB header copies at 0 and
/// 16 KiB, key slot areas from 32 KiB, data after them.
pub fn luks2(s: &Luks2Spec) -> Vec<u8> {
    let (cn, mode) = s.encryption.split_once('-').unwrap();
    let algo = Algo::from_name(cn).unwrap();
    let mk = rand_bytes(3, s.key_bytes);
    let stripes = 4000usize;
    let area_len = (s.key_bytes * stripes).div_ceil(4096) * 4096;
    let data_off = L2_AREA + area_len * s.passwords.len().max(1);
    let data_off = data_off.div_ceil(1 << 20) * (1 << 20);
    let mut img = vec![0u8; data_off];
    let mut keyslots = serde_json::Map::new();
    for (i, pw) in s.passwords.iter().enumerate() {
        let salt = rand_bytes(30 + i as u64, 32);
        let mut kdf = s.kdf.clone();
        kdf["salt"] = b64(&salt).into();
        let k = crate::luks::derive_kdf_json(&kdf, pw, s.key_bytes);
        let mut mat = af_split(&mk, stripes, HashAlg::Sha256, 40 + i as u64);
        mat.resize(mat.len().div_ceil(512) * 512, 0);
        let c = SectorCipher::dm(algo, mode, &k).unwrap();
        encrypt_sectors(&c, &mut mat, 512, 0);
        let off = L2_AREA + i * area_len;
        img[off..off + mat.len()].copy_from_slice(&mat);
        keyslots.insert(
            i.to_string(),
            serde_json::json!({
                "type": "luks2", "key_size": s.key_bytes,
                "af": {"type": "luks1", "stripes": stripes, "hash": "sha256"},
                "area": {"type": "raw", "offset": off.to_string(), "size": area_len.to_string(),
                         "encryption": s.encryption, "key_size": s.key_bytes},
                "kdf": kdf,
            }),
        );
    }
    let dsalt = rand_bytes(50, 32);
    let mut dg = [0u8; 32];
    HashAlg::Sha256.pbkdf2(&mk, &dsalt, 9, &mut dg).unwrap();
    let ids: Vec<String> = (0..s.passwords.len()).map(|i| i.to_string()).collect();
    let json = serde_json::json!({
        "keyslots": keyslots,
        "tokens": {},
        "segments": {"0": {"type": "crypt", "offset": data_off.to_string(), "size": "dynamic",
                           "iv_tweak": "0", "encryption": s.encryption, "sector_size": s.sector_size}},
        "digests": {"0": {"type": "pbkdf2", "keyslots": ids, "segments": ["0"], "hash": "sha256",
                          "iterations": 9, "salt": b64(&dsalt), "digest": b64(&dg)}},
        "config": {"json_size": (L2_HDR - 4096).to_string(), "keyslots_size": (data_off - L2_AREA).to_string()},
    });
    let text = serde_json::to_vec(&json).unwrap();
    for (copy, (off, magic)) in [(0usize, MAGIC), (L2_HDR, MAGIC2)].into_iter().enumerate() {
        let mut h = vec![0u8; L2_HDR];
        h[..6].copy_from_slice(&magic);
        h[6..8].copy_from_slice(&2u16.to_be_bytes());
        h[8..16].copy_from_slice(&(L2_HDR as u64).to_be_bytes());
        h[16..24].copy_from_slice(&7u64.to_be_bytes());
        h[24..28].copy_from_slice(b"test");
        h[72..78].copy_from_slice(b"sha256");
        h[104..168].copy_from_slice(&rand_bytes(60 + copy as u64, 64));
        h[168..172].copy_from_slice(b"uuid");
        h[256..264].copy_from_slice(&(off as u64).to_be_bytes());
        h[4096..4096 + text.len()].copy_from_slice(&text);
        let cs = HashAlg::Sha256.digest(&h);
        h[448..480].copy_from_slice(&cs);
        img[off..off + L2_HDR].copy_from_slice(&h);
    }
    let mut data = s.data.to_vec();
    let c = SectorCipher::dm(algo, mode, &mk).unwrap();
    encrypt_sectors(&c, &mut data, s.sector_size, 0);
    img.extend_from_slice(&data);
    img
}

pub fn src(img: &[u8], bad: &[(u64, u64)]) -> Source<Cursor<Vec<u8>>> {
    let bad = BadRanges::from_ranges(bad.iter().map(|&(a, b)| ByteRange::new(a, b)));
    Source::new(Cursor::new(img.to_vec()), 0, None, &bad).unwrap()
}

pub fn read_all<R: Read + Seek>(v: &mut View<R>) -> Vec<u8> {
    let mut out = Vec::new();
    v.seek(SeekFrom::Start(0)).unwrap();
    v.read_to_end(&mut out).unwrap();
    out
}

/// A BitLocker test volume.
pub struct BdeSpec<'a> {
    /// Encryption method (0x8000 ..= 0x8005).
    pub method: u16,
    /// Sector size.
    pub bps: u32,
    /// Volume size (a multiple of 64 KiB, at least 1 MiB).
    pub size: usize,
    /// BitLocker To Go volume header.
    pub togo: bool,
    /// User password protector.
    pub password: Option<&'a str>,
    /// Recovery password protector.
    pub recovery: Option<&'a str>,
    /// Startup key protector with this key id.
    pub startup: Option<[u8; 16]>,
    /// Clear key protector (protection suspended).
    pub clear: bool,
    /// What the volume holds (padded to `size`; the metadata areas and the
    /// stored header copy read as zeros, so keep them free); default:
    /// [`payload`].
    pub data: Option<&'a [u8]>,
}

/// A BitLocker test volume and what it decrypts to.
pub struct Bde {
    /// The volume.
    pub img: Vec<u8>,
    /// Its decrypted view.
    pub plain: Vec<u8>,
    /// The .BEK file of the startup key protector.
    pub bek: Option<Vec<u8>>,
    /// Metadata block offsets.
    pub meta: [u64; 3],
}

fn bde_entry(et: u16, vt: u16, data: &[u8]) -> Vec<u8> {
    let mut e = Vec::with_capacity(8 + data.len());
    e.extend_from_slice(&((8 + data.len()) as u16).to_le_bytes());
    e.extend_from_slice(&et.to_le_bytes());
    e.extend_from_slice(&vt.to_le_bytes());
    e.extend_from_slice(&1u16.to_le_bytes());
    e.extend_from_slice(data);
    e
}

fn bde_blob(method: u32, key: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&((12 + key.len()) as u16).to_le_bytes());
    b.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
    b.extend_from_slice(&method.to_le_bytes());
    b.extend_from_slice(key);
    b
}

fn bde_protector(id: [u8; 16], kind: u16, children: &[Vec<u8>]) -> Vec<u8> {
    let mut d = id.to_vec();
    d.extend_from_slice(&0x01d6_0000_0000_0000u64.to_le_bytes());
    d.extend_from_slice(&0u16.to_le_bytes());
    d.extend_from_slice(&kind.to_le_bytes());
    for c in children {
        d.extend_from_slice(c);
    }
    bde_entry(0x0002, 8, &d)
}

/// Write a BitLocker volume (Windows 7 layout, or To Go).
pub fn bitlocker(s: &BdeSpec) -> Bde {
    use crate::bitlocker as bl;
    let size = s.size;
    let bps = u64::from(s.bps);
    let q = (size / 4) as u64 / bl::META_AREA * bl::META_AREA;
    let meta = [q, 2 * q, 3 * q];
    let vh = q + bl::META_AREA;
    let hdr_sectors = (8192 / bps) as u32;
    let mut nonce_n = 0u32;
    let mut nonce = || {
        nonce_n += 1;
        let mut n = [0u8; 12];
        n[..8].copy_from_slice(&0x01d6_1234_5678_9abcu64.to_le_bytes());
        n[8..].copy_from_slice(&nonce_n.to_le_bytes());
        n
    };
    let vmk = rand_bytes(11, 32);
    let fvek_len = match s.method {
        0x8000 | 0x8001 | 0x8005 => 64,
        0x8002 => 16,
        _ => 32,
    };
    let fvek = rand_bytes(12, fvek_len);
    let vmk_blob = bde_blob(0x2003, &vmk);
    let mut ents = vec![bde_entry(
        0x0007,
        2,
        &"DESKTOP-TEST C: 01/01/2026"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .chain([0, 0])
            .collect::<Vec<u8>>(),
    )];
    let stretched =
        |init: &[u8], salt: &[u8; 16]| bl::stretch(init.try_into().unwrap(), salt).to_vec();
    if let Some(pw) = s.password {
        let salt: [u8; 16] = rand_bytes(13, 16).try_into().unwrap();
        let w: Vec<u8> = pw.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let init = HashAlg::Sha256.digest(&HashAlg::Sha256.digest(&w));
        let k = stretched(&init, &salt);
        let mut st = 0x1001u32.to_le_bytes().to_vec();
        st.extend_from_slice(&salt);
        ents.push(bde_protector(
            [0x21; 16],
            bl::PROT_PASSWORD,
            &[
                bde_entry(0, 3, &st),
                bde_entry(0, 5, &bl::ccm_seal(&k, &nonce(), &vmk_blob)),
            ],
        ));
    }
    if let Some(rp) = s.recovery {
        let salt: [u8; 16] = rand_bytes(14, 16).try_into().unwrap();
        let rk = bl::recovery_key(rp.as_bytes()).unwrap().unwrap();
        let init = HashAlg::Sha256.digest(&rk);
        let k = stretched(&init, &salt);
        let mut st = 0x1000u32.to_le_bytes().to_vec();
        st.extend_from_slice(&salt);
        ents.push(bde_protector(
            [0x08; 16],
            bl::PROT_RECOVERY,
            &[
                bde_entry(0, 3, &st),
                bde_entry(0, 5, &bl::ccm_seal(&k, &nonce(), &vmk_blob)),
            ],
        ));
    }
    let mut bek = None;
    if let Some(id) = s.startup {
        let k = rand_bytes(15, 32);
        ents.push(bde_protector(
            id,
            bl::PROT_STARTUP,
            &[bde_entry(0, 5, &bl::ccm_seal(&k, &nonce(), &vmk_blob))],
        ));
        let mut kd = 0x2002u32.to_le_bytes().to_vec();
        kd.extend_from_slice(&k);
        let mut ext = id.to_vec();
        ext.extend_from_slice(&[0; 8]);
        ext.extend_from_slice(&bde_entry(0, 1, &kd));
        let e = bde_entry(0x0006, 9, &ext);
        let mut f = Vec::new();
        let total = (48 + e.len()) as u32;
        for v in [total, 1, 48, total] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.extend_from_slice(&id);
        f.extend_from_slice(&[0; 16]);
        f.extend_from_slice(&e);
        bek = Some(f);
    }
    if s.clear {
        let ck = rand_bytes(16, 32);
        let mut kd = 0x2000u32.to_le_bytes().to_vec();
        kd.extend_from_slice(&ck);
        ents.push(bde_protector(
            [0x00; 16],
            bl::PROT_CLEAR,
            &[
                bde_entry(0, 1, &kd),
                bde_entry(0, 5, &bl::ccm_seal(&ck, &nonce(), &vmk_blob)),
            ],
        ));
    }
    ents.push(bde_entry(
        0x0003,
        5,
        &bl::ccm_seal(&vmk, &nonce(), &bde_blob(u32::from(s.method), &fvek)),
    ));
    let body: Vec<u8> = ents.concat();
    let msize = (48 + body.len()) as u32;
    let mut block = Vec::new();
    block.extend_from_slice(bl::SIG);
    block.extend_from_slice(&64u16.to_le_bytes());
    for v in [2u16, 4, 4] {
        block.extend_from_slice(&v.to_le_bytes());
    }
    block.extend_from_slice(&(size as u64).to_le_bytes());
    block.extend_from_slice(&0u32.to_le_bytes());
    block.extend_from_slice(&hdr_sectors.to_le_bytes());
    for o in meta {
        block.extend_from_slice(&o.to_le_bytes());
    }
    block.extend_from_slice(&vh.to_le_bytes());
    for v in [msize, 1, 48, msize] {
        block.extend_from_slice(&v.to_le_bytes());
    }
    block.extend_from_slice(&[0x5a; 16]);
    block.extend_from_slice(&9u32.to_le_bytes());
    block.extend_from_slice(&s.method.to_le_bytes());
    block.extend_from_slice(&s.method.to_le_bytes());
    block.extend_from_slice(&0x01d6_0000_0000_0000u64.to_le_bytes());
    block.extend_from_slice(&body);

    let xts = s.method >= 0x8004;
    let regions = bl::test_layout(size as u64, size as u64, hdr_sectors, meta, vh, bps, xts);
    let mut plain = match s.data {
        Some(d) => {
            let mut v = d.to_vec();
            v.resize(size, 0);
            v
        }
        None => payload(size),
    };
    for r in &regions {
        if r.kind == crate::RegionKind::Zero {
            plain[r.plain as usize..(r.plain + r.len) as usize].fill(0);
        }
    }
    let k = |a: usize, b: usize| crate::cipher::Blk::new(Algo::Aes, &fvek[a..b]).unwrap();
    let n = if matches!(s.method, 0x8000 | 0x8002 | 0x8004) {
        16
    } else {
        32
    };
    let c = match s.method {
        0x8000 | 0x8001 => SectorCipher::BitLockerCbc {
            k: k(0, n),
            elephant: Some(k(32, 32 + n)),
        },
        0x8002 | 0x8003 => SectorCipher::BitLockerCbc {
            k: k(0, n),
            elephant: None,
        },
        _ => SectorCipher::Xts {
            k1: k(0, n),
            k2: k(n, 2 * n),
            iv: cipher::IvGen::Plain64,
        },
    };
    let mut img = vec![0u8; size];
    let mut scratch = Vec::new();
    for r in &regions {
        let p = &plain[r.plain as usize..(r.plain + r.len) as usize];
        match r.kind {
            crate::RegionKind::Crypt { src, iv, iv_step } => {
                let mut d = p.to_vec();
                for (i, ch) in d.chunks_mut(bps as usize).enumerate() {
                    c.encrypt(iv + i as u64 * iv_step, ch, &mut scratch);
                }
                img[src as usize..src as usize + d.len()].copy_from_slice(&d);
            }
            crate::RegionKind::Plain { src } => {
                img[src as usize..src as usize + p.len()].copy_from_slice(p)
            }
            crate::RegionKind::Zero => {}
        }
    }
    for o in meta {
        img[o as usize..o as usize + block.len()].copy_from_slice(&block);
    }
    let boot = &mut img[..512];
    boot.fill(0);
    let at = if s.togo {
        boot[3..11].copy_from_slice(bl::TOGO_OEM);
        424
    } else {
        boot[3..11].copy_from_slice(bl::SIG);
        160
    };
    boot[11..13].copy_from_slice(&(s.bps as u16).to_le_bytes());
    boot[at..at + 16].copy_from_slice(&bl::GUID);
    for (i, o) in meta.iter().enumerate() {
        boot[at + 16 + 8 * i..at + 24 + 8 * i].copy_from_slice(&o.to_le_bytes());
    }
    boot[510] = 0x55;
    boot[511] = 0xaa;
    Bde {
        img,
        plain,
        bek,
        meta,
    }
}

/// A VeraCrypt or TrueCrypt test volume (a file container).
pub struct VeraSpec<'a> {
    /// The password.
    pub password: &'a [u8],
    /// PBKDF2 PRF (not Argon2id).
    pub prf: crate::vera::Prf,
    /// PIM (0: default).
    pub pim: u32,
    /// TrueCrypt header ("TRUE", TrueCrypt iteration counts).
    pub truecrypt: bool,
    /// Algorithm, by its VeraCrypt name (`AES`, `Serpent-AES` ...).
    pub combo: &'a str,
    /// The outer volume's data (a multiple of 512 bytes).
    pub data: &'a [u8],
    /// A hidden volume: its password and data, stored at the end of the
    /// outer volume's data area.
    pub hidden: Option<(&'a [u8], &'a [u8])>,
}

fn vera_header(
    s: &VeraSpec,
    pw: &[u8],
    seed: u64,
    keys: &[u8],
    hidden_size: u64,
    scope: (u64, u64),
) -> Vec<u8> {
    use crate::vera::{cascade, COMBOS};
    let combo = COMBOS.iter().find(|c| c.name == s.combo).expect("combo");
    let n = combo.layers.len();
    let mut h = vec![0u8; 512];
    h[..64].copy_from_slice(&rand_bytes(seed, 64));
    h[64..68].copy_from_slice(if s.truecrypt { b"TRUE" } else { b"VERA" });
    h[68..70].copy_from_slice(&5u16.to_be_bytes());
    h[70..72].copy_from_slice(&0x010bu16.to_be_bytes());
    h[92..100].copy_from_slice(&hidden_size.to_be_bytes());
    h[100..108].copy_from_slice(&scope.1.to_be_bytes());
    h[108..116].copy_from_slice(&scope.0.to_be_bytes());
    h[116..124].copy_from_slice(&scope.1.to_be_bytes());
    h[128..132].copy_from_slice(&512u32.to_be_bytes());
    h[256..256 + keys.len()].copy_from_slice(keys);
    let c = crc32fast::hash(&h[256..512]);
    h[72..76].copy_from_slice(&c.to_be_bytes());
    let c = crc32fast::hash(&h[64..252]);
    h[252..256].copy_from_slice(&c.to_be_bytes());
    let mut dk = vec![0u8; 64 * n];
    let iters = s.prf.iterations(s.pim, false, s.truecrypt);
    s.prf
        .hash()
        .expect("PBKDF2 PRF")
        .pbkdf2(pw, &h[..64], iters, &mut dk)
        .unwrap();
    let mut scratch = Vec::new();
    for (k1, k2) in cascade(combo, &dk).unwrap().iter().rev() {
        cipher::xts_encrypt(k1, k2, [0; 16], &mut h[64..], &mut scratch);
    }
    h
}

/// Write a VeraCrypt/TrueCrypt volume: headers at 0 and 64 KiB, data at
/// 128 KiB, backup headers in the last 128 KiB.
pub fn vera(s: &VeraSpec) -> Vec<u8> {
    use crate::vera::{cascade, COMBOS, DATA_OFFSET, HIDDEN_OFFSET};
    let combo = COMBOS.iter().find(|c| c.name == s.combo).expect("combo");
    let n = combo.layers.len();
    let dlen = s.data.len() as u64;
    let total = DATA_OFFSET + dlen + 2 * HIDDEN_OFFSET;
    let mut img = rand_bytes(21, total as usize);
    let mut scratch = Vec::new();
    let mut put = |img: &mut Vec<u8>, keys: &[u8], at: u64, data: &[u8]| {
        let layers = cascade(combo, keys).unwrap();
        let mut d = data.to_vec();
        for (i, ch) in d.chunks_mut(512).enumerate() {
            let mut tw = [0u8; 16];
            tw[..8].copy_from_slice(&(at / 512 + i as u64).to_le_bytes());
            for (k1, k2) in layers.iter().rev() {
                cipher::xts_encrypt(k1, k2, tw, ch, &mut scratch);
            }
        }
        img[at as usize..at as usize + d.len()].copy_from_slice(&d);
    };
    let keys = rand_bytes(22, 64 * n);
    let hidden_size = s.hidden.map_or(0, |(_, d)| d.len() as u64);
    put(&mut img, &keys, DATA_OFFSET, s.data);
    let h = vera_header(s, s.password, 23, &keys, hidden_size, (DATA_OFFSET, dlen));
    img[..512].copy_from_slice(&h);
    let b = vera_header(s, s.password, 24, &keys, hidden_size, (DATA_OFFSET, dlen));
    let at = (total - 2 * HIDDEN_OFFSET) as usize;
    img[at..at + 512].copy_from_slice(&b);
    if let Some((pw, data)) = s.hidden {
        let hk = rand_bytes(25, 64 * n);
        let off = DATA_OFFSET + dlen - data.len() as u64;
        put(&mut img, &hk, off, data);
        let scope = (off, data.len() as u64);
        let h = vera_header(s, pw, 26, &hk, 0, scope);
        let at = HIDDEN_OFFSET as usize;
        img[at..at + 512].copy_from_slice(&h);
        let b = vera_header(s, pw, 27, &hk, 0, scope);
        let at = (total - HIDDEN_OFFSET) as usize;
        img[at..at + 512].copy_from_slice(&b);
    }
    img
}
