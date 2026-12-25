// SPDX-License-Identifier: GPL-3.0-or-later
//! LUKS1 and LUKS2: header and metadata parsing, key slot unlocking (PBKDF2,
//! Argon2i, Argon2id; anti-forensic split), the volume key digest check, and
//! the data segment layout.
//!
//! Provenance: written from "LUKS1 On-Disk Format Specification" version
//! 1.2.3 (Clemens Fruhwirth, 2018: the phdr and key slot layout, the
//! AF-split/merge with its H1/diffuse function, the master key digest), and
//! "LUKS2 On-Disk Format Specification" version 1.1.x (Milan Broz: the binary
//! header, the two header copies and the secondary header offsets, the
//! header checksum, the JSON metadata objects keyslots/segments/digests/
//! config). cryptsetup was used only as a black-box oracle (to create test
//! volumes and dump their volume keys); its source code was not read.

use std::io::{Read, Seek};

use base64::Engine as _;
use serde_json::Value;
use zeroize::Zeroize;

use crate::cipher::{xor, Algo, SectorCipher};
use crate::hash::{argon2, secret, Argon2Kind, HashAlg, SecretBytes};
use crate::view::{Region, RegionKind, Source, Volume};
use crate::{be32, be64, cstr, Error, HeaderCopy, Info, Key, Scheme, Slot, Unlocked};

/// Primary header magic ("LUKS" 0xBA 0xBE).
pub const MAGIC: [u8; 6] = *b"LUKS\xba\xbe";
/// LUKS2 secondary header magic ("SKUL" 0xBA 0xBE).
pub const MAGIC2: [u8; 6] = *b"SKUL\xba\xbe";
/// Where a LUKS2 secondary header may start (LUKS2 spec, 2.1: the offsets
/// allowed for the binary header sizes 16 KiB .. 4 MiB).
pub const SECONDARY_OFFSETS: [u64; 9] = [
    0x4000, 0x8000, 0x10000, 0x20000, 0x40000, 0x80000, 0x100000, 0x200000, 0x400000,
];
/// LUKS1 key slot "active" marker.
const KEY_ENABLED: u32 = 0x00AC_71F3;
/// LUKS1 key slot "inactive" marker.
const KEY_DISABLED: u32 = 0x0000_DEAD;
/// LUKS1 phdr size.
const PHDR1: usize = 592;
/// Most AF stripes accepted (cryptsetup uses 4000).
const MAX_STRIPES: u64 = 1 << 16;
/// Most volume key bytes accepted.
const MAX_KEY: u64 = 256;

/// Which LUKS version has a header in `src` (primary, or a LUKS2 secondary).
pub fn detect<R: Read + Seek>(src: &mut Source<R>) -> Option<Scheme> {
    if let Ok(h) = src.read(0, 8) {
        if h[..6] == MAGIC {
            match u16::from_be_bytes([h[6], h[7]]) {
                1 => return Some(Scheme::Luks1),
                2 => return Some(Scheme::Luks2),
                _ => {}
            }
        }
    }
    for off in SECONDARY_OFFSETS {
        if let Ok(h) = src.read(off, 8) {
            if h[..6] == MAGIC2 && u16::from_be_bytes([h[6], h[7]]) == 2 {
                return Some(Scheme::Luks2);
            }
        }
    }
    None
}

/// A LUKS1 key slot.
#[derive(Debug, Clone)]
struct Slot1 {
    active: u32,
    iterations: u32,
    salt: [u8; 32],
    km_offset: u32,
    stripes: u32,
}

/// A LUKS1 phdr.
#[derive(Debug, Clone)]
struct Hdr1 {
    cipher_name: String,
    cipher_mode: String,
    hash: String,
    payload_offset: u32,
    key_bytes: u32,
    mk_digest: [u8; 20],
    mk_salt: [u8; 32],
    mk_iter: u32,
    uuid: String,
    slots: Vec<Slot1>,
}

fn parse1(h: &[u8]) -> Option<Hdr1> {
    if h.len() < PHDR1 || h[..6] != MAGIC || u16::from_be_bytes([h[6], h[7]]) != 1 {
        return None;
    }
    let mut mk_digest = [0u8; 20];
    mk_digest.copy_from_slice(&h[112..132]);
    let mut mk_salt = [0u8; 32];
    mk_salt.copy_from_slice(&h[132..164]);
    let slots = (0..8)
        .map(|i| {
            let o = 208 + i * 48;
            let mut salt = [0u8; 32];
            salt.copy_from_slice(&h[o + 8..o + 40]);
            Slot1 {
                active: be32(h, o),
                iterations: be32(h, o + 4),
                salt,
                km_offset: be32(h, o + 40),
                stripes: be32(h, o + 44),
            }
        })
        .collect();
    Some(Hdr1 {
        cipher_name: cstr(&h[8..40]),
        cipher_mode: cstr(&h[40..72]),
        hash: cstr(&h[72..104]),
        payload_offset: be32(h, 104),
        key_bytes: be32(h, 108),
        mk_digest,
        mk_salt,
        mk_iter: be32(h, 164),
        uuid: cstr(&h[168..208]),
        slots,
    })
}

/// LUKS's anti-forensic merge (LUKS1 spec, 2.4): `stripes` stripes of
/// `key_len` bytes back into the key.
pub fn af_merge(material: &[u8], key_len: usize, stripes: usize, h: HashAlg) -> SecretBytes {
    let mut d = secret(key_len);
    for i in 0..stripes.saturating_sub(1) {
        xor(&mut d, &material[i * key_len..(i + 1) * key_len]);
        diffuse(&mut d, h);
    }
    let last = stripes.saturating_sub(1);
    xor(&mut d, &material[last * key_len..(last + 1) * key_len]);
    d
}

/// The AF diffuse function: each digest-sized block `j` of `buf` becomes
/// H(be32(j) || block), truncated to the block.
pub fn diffuse(buf: &mut [u8], h: HashAlg) {
    let ds = h.digest_len();
    for (j, ch) in buf.chunks_mut(ds).enumerate() {
        let mut out = h.digest_parts(&[&(j as u32).to_be_bytes(), ch]);
        ch.copy_from_slice(&out[..ch.len()]);
        out.zeroize();
    }
}

/// Split `spec` (`aes-xts-plain64`) into the algorithm and the mode.
fn split_spec(spec: &str) -> Result<(Algo, String), String> {
    let (a, m) = spec
        .split_once('-')
        .ok_or_else(|| format!("unsupported cipher '{spec}'"))?;
    let algo = Algo::from_name(a).ok_or_else(|| format!("unsupported cipher '{a}'"))?;
    Ok((algo, m.to_string()))
}

/// Decrypt a key slot's material area (512-byte sectors numbered from 0) and
/// merge the stripes into a candidate volume key.
#[allow(clippy::too_many_arguments)]
fn open_material<R: Read + Seek>(
    src: &mut Source<R>,
    off: u64,
    algo: Algo,
    mode: &str,
    slot_key: &[u8],
    key_len: usize,
    stripes: usize,
    af_hash: HashAlg,
) -> Result<SecretBytes, String> {
    let len = key_len * stripes;
    let padded = len.div_ceil(512) * 512;
    let raw = src.read(off, padded).map_err(|e| e.to_string())?;
    let mut m = SecretBytes::new(raw);
    let c = SectorCipher::dm(algo, mode, slot_key)?;
    let mut scratch = Vec::new();
    for (n, ch) in m.chunks_mut(512).enumerate() {
        c.decrypt(n as u64, ch, &mut scratch);
    }
    scratch.zeroize();
    Ok(af_merge(&m[..len], key_len, stripes, af_hash))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The LUKS1 header, if any.
fn read1<R: Read + Seek>(src: &mut Source<R>) -> Option<Result<Hdr1, String>> {
    let h = match src.read(0, PHDR1) {
        Ok(h) => h,
        Err(e) => {
            return src
                .read(0, 8)
                .ok()
                .filter(|m| m[..6] == MAGIC && m[6..8] == [0, 1])
                .map(|_| Err(e.to_string()));
        }
    };
    if h[..6] != MAGIC || h[6..8] != [0, 1] {
        return None;
    }
    Some(parse1(&h).ok_or_else(|| "unparsable".to_string()))
}

fn info1(src_len: u64, h: &Hdr1, readable: &dyn Fn(u64, u64) -> bool) -> Info {
    let keyslots = h
        .slots
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let len = (h.key_bytes as u64 * s.stripes as u64).div_ceil(512) * 512;
            let state = match s.active {
                KEY_ENABLED if !readable(s.km_offset as u64 * 512, len) => {
                    "active, key material unreadable".to_string()
                }
                KEY_ENABLED => "active".to_string(),
                KEY_DISABLED => "inactive".to_string(),
                v => format!("invalid state 0x{v:08x}"),
            };
            Slot {
                id: i.to_string(),
                kind: "passphrase or key file".into(),
                state,
                kdf: (s.active == KEY_ENABLED)
                    .then(|| format!("pbkdf2-{} ({} iterations)", h.hash, s.iterations)),
            }
        })
        .collect();
    let data_offset = h.payload_offset as u64 * 512;
    Info {
        scheme: Scheme::Luks1,
        version: Some(1),
        uuid: Some(h.uuid.clone()).filter(|u| !u.is_empty()),
        label: None,
        cipher: Some(format!("{}-{}", h.cipher_name, h.cipher_mode)),
        key_bits: Some(h.key_bytes * 8),
        sector_size: Some(512),
        data_offset: Some(data_offset),
        data_size: Some(src_len.saturating_sub(data_offset)),
        headers: vec![HeaderCopy {
            name: "header".into(),
            offset: 0,
            state: "ok".into(),
            seqid: None,
        }],
        keyslots,
        notes: vec!["LUKS1 keeps a single header: there is no backup copy on the volume".into()],
    }
}

fn unlock1<R: Read + Seek>(src: &mut Source<R>, h: &Hdr1, key: &Key) -> Result<Volume, Error> {
    let hash = HashAlg::from_name(&h.hash)
        .ok_or_else(|| Error::Unsupported(format!("hash '{}'", h.hash)))?;
    let algo = Algo::from_name(&h.cipher_name)
        .ok_or_else(|| Error::Unsupported(format!("cipher '{}'", h.cipher_name)))?;
    let kb = h.key_bytes as usize;
    if kb == 0 || kb as u64 > MAX_KEY {
        return Err(Error::Damaged(format!("implausible key size {kb}")));
    }
    // Check the cipher spec before spending time on key derivation.
    SectorCipher::dm(algo, &h.cipher_mode, &vec![0u8; kb]).map_err(Error::Unsupported)?;
    let mut tried = Vec::new();
    let mut skipped = Vec::new();
    for (i, s) in h.slots.iter().enumerate() {
        if s.active != KEY_ENABLED {
            continue;
        }
        if s.stripes == 0 || s.stripes as u64 > MAX_STRIPES {
            skipped.push(format!("slot {i}: implausible stripes {}", s.stripes));
            continue;
        }
        let mut dk = secret(kb);
        if let Err(e) = hash.pbkdf2(key.bytes(), &s.salt, s.iterations as u64, &mut dk) {
            skipped.push(format!("slot {i}: {e}"));
            continue;
        }
        let mk = match open_material(
            src,
            s.km_offset as u64 * 512,
            algo,
            &h.cipher_mode,
            &dk,
            kb,
            s.stripes as usize,
            hash,
        ) {
            Ok(mk) => mk,
            Err(e) => {
                skipped.push(format!("slot {i}: key material {e}"));
                continue;
            }
        };
        tried.push(i.to_string());
        let mut d = [0u8; 20];
        hash.pbkdf2(&mk, &h.mk_salt, h.mk_iter as u64, &mut d)
            .map_err(Error::Damaged)?;
        if ct_eq(&d, &h.mk_digest) {
            let cipher = SectorCipher::dm(algo, &h.cipher_mode, &mk).map_err(Error::Unsupported)?;
            let data = h.payload_offset as u64 * 512;
            let size = src.len().saturating_sub(data);
            return Ok(Volume {
                info: Unlocked {
                    scheme: Scheme::Luks1,
                    cipher: format!("{}-{}", h.cipher_name, h.cipher_mode),
                    key_bits: h.key_bytes * 8,
                    sector_size: 512,
                    data_offset: data,
                    size,
                    header: "header".into(),
                    keyslot: Some(i.to_string()),
                    kdf: Some(format!("pbkdf2-{}", h.hash)),
                    notes: skipped,
                },
                cipher,
                unit: 512,
                size,
                regions: vec![Region {
                    plain: 0,
                    len: size,
                    kind: RegionKind::Crypt {
                        src: data,
                        iv: 0,
                        iv_step: 1,
                    },
                }],
            });
        }
    }
    Err(no_slot(&tried, &skipped))
}

fn no_slot(tried: &[String], skipped: &[String]) -> Error {
    if tried.is_empty() {
        let why = if skipped.is_empty() {
            "no active key slot".to_string()
        } else {
            skipped.join("; ")
        };
        Error::Damaged(format!("no key slot could be tried ({why})"))
    } else {
        let mut s = format!("tried key slot(s) {} once each", tried.join(", "));
        if !skipped.is_empty() {
            s.push_str(&format!("; not tried: {}", skipped.join("; ")));
        }
        Error::WrongKey(s)
    }
}

// ---------------------------------------------------------------- LUKS2 --

/// A LUKS2 header copy that passed its checks.
#[derive(Debug, Clone)]
struct Hdr2 {
    name: &'static str,
    offset: u64,
    seqid: u64,
    label: String,
    uuid: String,
    json: Value,
}

/// Read and check the LUKS2 header copy at `off`.
fn read2<R: Read + Seek>(
    src: &mut Source<R>,
    off: u64,
    magic: &[u8; 6],
    name: &'static str,
) -> Result<Hdr2, String> {
    let b = src.read(off, 4096).map_err(|_| "unreadable".to_string())?;
    if b[..6] != *magic {
        return Err("no header here".into());
    }
    if u16::from_be_bytes([b[6], b[7]]) != 2 {
        return Err("not version 2".into());
    }
    let hdr_size = be64(&b, 8);
    if !(0x4000..=0x40_0000).contains(&hdr_size) || !hdr_size.is_power_of_two() {
        return Err(format!("invalid header size {hdr_size}"));
    }
    if be64(&b, 256) != off {
        return Err(format!("records offset {} instead of {off}", be64(&b, 256)));
    }
    let all = src
        .read(off, hdr_size as usize)
        .map_err(|_| "metadata area unreadable".to_string())?;
    let alg_name = cstr(&b[72..104]);
    let alg = HashAlg::from_name(&alg_name)
        .ok_or_else(|| format!("unsupported checksum '{alg_name}'"))?;
    let mut z = all.clone();
    z[448..512].fill(0);
    let want = alg.digest(&z);
    if b[448..448 + want.len()] != want[..] {
        return Err("checksum mismatch".into());
    }
    let json_area = &all[4096..];
    let end = json_area
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(json_area.len());
    let json: Value = serde_json::from_slice(&json_area[..end])
        .map_err(|e| format!("JSON metadata invalid: {e}"))?;
    if !json.is_object() {
        return Err("JSON metadata is not an object".into());
    }
    Ok(Hdr2 {
        name,
        offset: off,
        seqid: be64(&b, 16),
        label: cstr(&b[24..72]),
        uuid: cstr(&b[168..208]),
        json,
    })
}

/// Every LUKS2 header copy found, with its state; the best valid one (the
/// highest sequence id).
fn headers2<R: Read + Seek>(src: &mut Source<R>) -> (Vec<HeaderCopy>, Option<Hdr2>) {
    let mut copies = Vec::new();
    let mut good: Vec<Hdr2> = Vec::new();
    let p = read2(src, 0, &MAGIC, "primary");
    // The secondary sits at the primary's size; when the primary cannot say,
    // look at every allowed offset.
    let mut sec_offsets: Vec<u64> = match src.read(0, 16) {
        Ok(b) if b[..6] == MAGIC => {
            let s = be64(&b, 8);
            if SECONDARY_OFFSETS.contains(&s) {
                vec![s]
            } else {
                SECONDARY_OFFSETS.to_vec()
            }
        }
        _ => SECONDARY_OFFSETS.to_vec(),
    };
    match p {
        Ok(h) => {
            copies.push(HeaderCopy {
                name: "primary".into(),
                offset: 0,
                state: "ok".into(),
                seqid: Some(h.seqid),
            });
            good.push(h);
        }
        Err(e) => copies.push(HeaderCopy {
            name: "primary".into(),
            offset: 0,
            state: e,
            seqid: None,
        }),
    }
    let mut found_secondary = false;
    let single = sec_offsets.len() == 1;
    for off in sec_offsets.drain(..) {
        match read2(src, off, &MAGIC2, "secondary") {
            Ok(h) => {
                copies.push(HeaderCopy {
                    name: "secondary".into(),
                    offset: off,
                    state: "ok".into(),
                    seqid: Some(h.seqid),
                });
                good.push(h);
                found_secondary = true;
                break;
            }
            Err(e) if single || e != "no header here" && e != "unreadable" => {
                copies.push(HeaderCopy {
                    name: "secondary".into(),
                    offset: off,
                    state: e,
                    seqid: None,
                });
                found_secondary = true;
                break;
            }
            Err(_) => {}
        }
    }
    if !found_secondary {
        copies.push(HeaderCopy {
            name: "secondary".into(),
            offset: 0,
            state: "not found at any allowed offset".into(),
            seqid: None,
        });
    }
    good.sort_by(|a, b| b.seqid.cmp(&a.seqid).then(a.offset.cmp(&b.offset)));
    (copies, good.into_iter().next())
}

fn jstr(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

/// A u64 that LUKS2 writes as a JSON string (offsets, sizes) or a number.
fn ju64(v: &Value, k: &str) -> Option<u64> {
    match v.get(k)? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn b64(v: &Value, k: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(v.get(k)?.as_str()?)
        .ok()
}

#[derive(Debug, Clone)]
enum Kdf2 {
    Pbkdf2 {
        hash: HashAlg,
        iterations: u64,
        salt: Vec<u8>,
    },
    Argon2 {
        kind: Argon2Kind,
        time: u64,
        memory: u64,
        cpus: u64,
        salt: Vec<u8>,
    },
}

impl Kdf2 {
    fn parse(v: &Value) -> Result<Kdf2, String> {
        let t = jstr(v, "type").unwrap_or_default();
        let salt = b64(v, "salt").ok_or("KDF salt missing")?;
        match t.as_str() {
            "pbkdf2" => {
                let h = jstr(v, "hash").unwrap_or_default();
                Ok(Kdf2::Pbkdf2 {
                    hash: HashAlg::from_name(&h).ok_or(format!("unsupported hash '{h}'"))?,
                    iterations: ju64(v, "iterations").ok_or("iterations missing")?,
                    salt,
                })
            }
            "argon2i" | "argon2id" => Ok(Kdf2::Argon2 {
                kind: if t == "argon2i" {
                    Argon2Kind::Argon2i
                } else {
                    Argon2Kind::Argon2id
                },
                time: ju64(v, "time").ok_or("time missing")?,
                memory: ju64(v, "memory").ok_or("memory missing")?,
                cpus: ju64(v, "cpus").ok_or("cpus missing")?,
                salt,
            }),
            _ => Err(format!("unsupported KDF '{t}'")),
        }
    }

    fn describe(&self) -> String {
        match self {
            Kdf2::Pbkdf2 {
                hash, iterations, ..
            } => format!("pbkdf2-{} ({iterations} iterations)", hash.name()),
            Kdf2::Argon2 {
                kind,
                time,
                memory,
                cpus,
                ..
            } => format!(
                "{} (time {time}, memory {memory} KiB, {cpus} threads)",
                match kind {
                    Argon2Kind::Argon2i => "argon2i",
                    Argon2Kind::Argon2id => "argon2id",
                }
            ),
        }
    }

    fn derive(&self, pw: &[u8], out: &mut [u8]) -> Result<(), String> {
        match self {
            Kdf2::Pbkdf2 {
                hash,
                iterations,
                salt,
            } => hash.pbkdf2(pw, salt, *iterations, out),
            Kdf2::Argon2 {
                kind,
                time,
                memory,
                cpus,
                salt,
            } => argon2(*kind, pw, salt, *time, *memory, *cpus, out),
        }
    }
}

#[derive(Debug, Clone)]
struct Keyslot2 {
    id: String,
    key_size: usize,
    stripes: usize,
    af_hash: HashAlg,
    area_offset: u64,
    area_size: u64,
    area_enc: String,
    area_key_size: usize,
    kdf: Kdf2,
    priority: i64,
}

fn keyslot2(id: &str, v: &Value) -> Result<Keyslot2, String> {
    let t = jstr(v, "type").unwrap_or_default();
    if t != "luks2" {
        return Err(format!("type '{t}' (not a passphrase key slot)"));
    }
    let af = v.get("af").ok_or("af missing")?;
    if jstr(af, "type").as_deref() != Some("luks1") {
        return Err("unsupported anti-forensic splitter".into());
    }
    let afh = jstr(af, "hash").unwrap_or_default();
    let area = v.get("area").ok_or("area missing")?;
    if jstr(area, "type").as_deref() != Some("raw") {
        return Err("unsupported key slot area type".into());
    }
    let key_size = ju64(v, "key_size").ok_or("key_size missing")?;
    let stripes = ju64(af, "stripes").ok_or("stripes missing")?;
    let area_key_size = ju64(area, "key_size").ok_or("area key_size missing")?;
    if key_size == 0 || key_size > MAX_KEY || area_key_size == 0 || area_key_size > MAX_KEY {
        return Err("implausible key size".into());
    }
    if stripes == 0 || stripes > MAX_STRIPES {
        return Err(format!("implausible stripes {stripes}"));
    }
    Ok(Keyslot2 {
        id: id.to_string(),
        key_size: key_size as usize,
        stripes: stripes as usize,
        af_hash: HashAlg::from_name(&afh).ok_or(format!("unsupported AF hash '{afh}'"))?,
        area_offset: ju64(area, "offset").ok_or("area offset missing")?,
        area_size: ju64(area, "size").ok_or("area size missing")?,
        area_enc: jstr(area, "encryption").ok_or("area encryption missing")?,
        area_key_size: area_key_size as usize,
        kdf: Kdf2::parse(v.get("kdf").ok_or("kdf missing")?)?,
        priority: v.get("priority").and_then(Value::as_i64).unwrap_or(1),
    })
}

#[derive(Debug, Clone)]
struct Segment2 {
    id: String,
    offset: u64,
    size: Option<u64>,
    iv_tweak: u64,
    encryption: String,
    sector_size: u64,
}

fn segment2(id: &str, v: &Value) -> Result<Segment2, String> {
    let t = jstr(v, "type").unwrap_or_default();
    if t != "crypt" {
        return Err(format!("segment type '{t}'"));
    }
    if v.get("integrity").is_some() {
        return Err("authenticated encryption (dm-integrity) segments".into());
    }
    let size = match v.get("size") {
        Some(Value::String(s)) if s == "dynamic" => None,
        _ => Some(ju64(v, "size").ok_or("segment size missing")?),
    };
    let sector_size = ju64(v, "sector_size").unwrap_or(512);
    if !matches!(sector_size, 512 | 1024 | 2048 | 4096) {
        return Err(format!("sector size {sector_size}"));
    }
    Ok(Segment2 {
        id: id.to_string(),
        offset: ju64(v, "offset").ok_or("segment offset missing")?,
        size,
        iv_tweak: ju64(v, "iv_tweak").unwrap_or(0),
        encryption: jstr(v, "encryption").ok_or("segment encryption missing")?,
        sector_size,
    })
}

#[derive(Debug, Clone)]
struct Digest2 {
    keyslots: Vec<String>,
    segments: Vec<String>,
    hash: HashAlg,
    iterations: u64,
    salt: Vec<u8>,
    digest: Vec<u8>,
}

fn digest2(v: &Value) -> Result<Digest2, String> {
    if jstr(v, "type").as_deref() != Some("pbkdf2") {
        return Err("unsupported digest type".into());
    }
    let list = |k: &str| -> Vec<String> {
        v.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let h = jstr(v, "hash").unwrap_or_default();
    Ok(Digest2 {
        keyslots: list("keyslots"),
        segments: list("segments"),
        hash: HashAlg::from_name(&h).ok_or(format!("unsupported hash '{h}'"))?,
        iterations: ju64(v, "iterations").ok_or("iterations missing")?,
        salt: b64(v, "salt").ok_or("salt missing")?,
        digest: b64(v, "digest").ok_or("digest missing")?,
    })
}

fn objects(v: &Value, k: &str) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = v
        .get(k)
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(a, b)| (a.clone(), b.clone())).collect())
        .unwrap_or_default();
    out.sort_by_key(|(id, _)| id.parse::<u64>().unwrap_or(u64::MAX));
    out
}

/// The one data segment of a LUKS2 volume.
fn data_segment(json: &Value) -> Result<Segment2, Error> {
    let segs = objects(json, "segments");
    match segs.len() {
        0 => Err(Error::Damaged("no data segment in the metadata".into())),
        1 => segment2(&segs[0].0, &segs[0].1).map_err(Error::Unsupported),
        n => Err(Error::Unsupported(format!(
            "{n} data segments (an interrupted re-encryption); finish it with cryptsetup first"
        ))),
    }
}

fn info2<R: Read + Seek>(src: &mut Source<R>) -> Option<Info> {
    let (headers, best) = headers2(src);
    let Some(h) = best else {
        return Some(Info {
            scheme: Scheme::Luks2,
            version: Some(2),
            uuid: None,
            label: None,
            cipher: None,
            key_bits: None,
            sector_size: None,
            data_offset: None,
            data_size: None,
            headers,
            keyslots: Vec::new(),
            notes: vec!["no usable header copy: the volume cannot be unlocked".into()],
        });
    };
    let mut notes = Vec::new();
    let seg = data_segment(&h.json);
    if let Err(e) = &seg {
        notes.push(e.to_string());
    }
    let seg = seg.ok();
    let mut keyslots = Vec::new();
    let mut key_bits = None;
    for (id, v) in objects(&h.json, "keyslots") {
        match keyslot2(&id, &v) {
            Ok(k) => {
                key_bits = Some(k.key_size as u32 * 8);
                let len = (k.key_size * k.stripes).div_ceil(512) as u64 * 512;
                let state = if k.area_size < len {
                    "area too small for its key material".into()
                } else if !src.readable(k.area_offset, len) {
                    "active, key material unreadable".into()
                } else if k.priority == 0 {
                    "active (priority: ignore)".into()
                } else {
                    "active".into()
                };
                keyslots.push(Slot {
                    id,
                    kind: "passphrase or key file".into(),
                    state,
                    kdf: Some(k.kdf.describe()),
                });
            }
            Err(e) => keyslots.push(Slot {
                id,
                kind: jstr(&v, "type").unwrap_or_else(|| "unknown".into()),
                state: format!("not usable: {e}"),
                kdf: None,
            }),
        }
    }
    if h.name == "secondary" {
        notes.push("the primary header is damaged; the secondary copy is used".into());
    }
    if !objects(&h.json, "tokens").is_empty() {
        notes.push("tokens (e.g. TPM2, FIDO2) are listed but not used".into());
    }
    Some(Info {
        scheme: Scheme::Luks2,
        version: Some(2),
        uuid: Some(h.uuid.clone()).filter(|u| !u.is_empty()),
        label: Some(h.label.clone()).filter(|u| !u.is_empty()),
        cipher: seg.as_ref().map(|s| s.encryption.clone()),
        key_bits,
        sector_size: seg.as_ref().map(|s| s.sector_size as u32),
        data_offset: seg.as_ref().map(|s| s.offset),
        data_size: seg
            .as_ref()
            .map(|s| s.size.unwrap_or_else(|| src.len().saturating_sub(s.offset))),
        headers,
        keyslots,
        notes,
    })
}

fn unlock2<R: Read + Seek>(src: &mut Source<R>, key: &Key) -> Result<Volume, Error> {
    let (headers, best) = headers2(src);
    let h = best.ok_or_else(|| {
        Error::Damaged(format!(
            "no usable LUKS2 header copy ({})",
            headers
                .iter()
                .map(|c| format!("{}: {}", c.name, c.state))
                .collect::<Vec<_>>()
                .join("; ")
        ))
    })?;
    let seg = data_segment(&h.json)?;
    let (algo, mode) = split_spec(&seg.encryption).map_err(Error::Unsupported)?;
    let digests: Vec<Digest2> = objects(&h.json, "digests")
        .iter()
        .filter_map(|(_, v)| digest2(v).ok())
        .filter(|d| d.segments.contains(&seg.id))
        .collect();
    if digests.is_empty() {
        return Err(Error::Damaged(
            "no volume key digest for the data segment".into(),
        ));
    }
    let mut slots = Vec::new();
    let mut skipped = Vec::new();
    for (id, v) in objects(&h.json, "keyslots") {
        match keyslot2(&id, &v) {
            Ok(k) if digests.iter().any(|d| d.keyslots.contains(&id)) => slots.push(k),
            Ok(_) => skipped.push(format!("slot {id}: not bound to the data segment")),
            Err(e) => skipped.push(format!("slot {id}: {e}")),
        }
    }
    // High priority first; priority 0 ("ignore") last, as LUKS2 intends.
    slots.sort_by_key(|k| match k.priority {
        2 => 0,
        0 => 2,
        _ => 1,
    });
    let mut tried = Vec::new();
    for k in &slots {
        let (aalgo, amode) = match split_spec(&k.area_enc) {
            Ok(x) => x,
            Err(e) => {
                skipped.push(format!("slot {}: {e}", k.id));
                continue;
            }
        };
        let len = (k.key_size * k.stripes).div_ceil(512) as u64 * 512;
        if k.area_size < len || !src.readable(k.area_offset, len) {
            skipped.push(format!("slot {}: key material unreadable", k.id));
            continue;
        }
        let mut dk = secret(k.area_key_size);
        if let Err(e) = k.kdf.derive(key.bytes(), &mut dk) {
            skipped.push(format!("slot {}: {e}", k.id));
            continue;
        }
        let mk = match open_material(
            src,
            k.area_offset,
            aalgo,
            &amode,
            &dk,
            k.key_size,
            k.stripes,
            k.af_hash,
        ) {
            Ok(m) => m,
            Err(e) => {
                skipped.push(format!("slot {}: {e}", k.id));
                continue;
            }
        };
        tried.push(k.id.clone());
        for d in digests.iter().filter(|d| d.keyslots.contains(&k.id)) {
            let mut out = vec![0u8; d.digest.len()];
            if d.hash.pbkdf2(&mk, &d.salt, d.iterations, &mut out).is_err() {
                continue;
            }
            if !ct_eq(&out, &d.digest) {
                continue;
            }
            let cipher = SectorCipher::dm(algo, &mode, &mk).map_err(Error::Unsupported)?;
            let avail = src.len().saturating_sub(seg.offset);
            let size = seg.size.map_or(avail, |s| s.min(avail)) / seg.sector_size * seg.sector_size;
            let mut notes = skipped.clone();
            if h.name == "secondary" {
                notes.push("the primary header is damaged; opened with the secondary copy".into());
            }
            if let Some(s) = seg.size {
                if s > avail {
                    notes.push(format!(
                        "the image is shorter than the volume ({avail} of {s} bytes)"
                    ));
                }
            }
            return Ok(Volume {
                info: Unlocked {
                    scheme: Scheme::Luks2,
                    cipher: seg.encryption.clone(),
                    key_bits: k.key_size as u32 * 8,
                    sector_size: seg.sector_size as u32,
                    data_offset: seg.offset,
                    size,
                    header: h.name.into(),
                    keyslot: Some(k.id.clone()),
                    kdf: Some(k.kdf.describe()),
                    notes,
                },
                cipher,
                unit: seg.sector_size,
                size,
                regions: vec![Region {
                    plain: 0,
                    len: size,
                    kind: RegionKind::Crypt {
                        src: seg.offset,
                        // IVs count 512-byte sectors even when the
                        // encryption sector is larger (observed: volumes
                        // cryptsetup 2.8 made with --sector-size 2048/4096
                        // decrypt like dm-crypt only this way).
                        iv: seg.iv_tweak,
                        iv_step: seg.sector_size / 512,
                    },
                }],
            });
        }
    }
    Err(no_slot(&tried, &skipped))
}

/// What the LUKS volume in `src` is, without a key.
pub fn info<R: Read + Seek>(src: &mut Source<R>) -> Option<Info> {
    match detect(src)? {
        Scheme::Luks1 => {
            let len = src.len();
            match read1(src)? {
                Ok(h) => {
                    let bad = src.bad().clone();
                    let readable = move |o: u64, n: u64| o + n <= len && !bad.overlaps(o, o + n);
                    Some(info1(len, &h, &readable))
                }
                Err(e) => Some(Info {
                    scheme: Scheme::Luks1,
                    version: Some(1),
                    uuid: None,
                    label: None,
                    cipher: None,
                    key_bits: None,
                    sector_size: None,
                    data_offset: None,
                    data_size: None,
                    headers: vec![HeaderCopy {
                        name: "header".into(),
                        offset: 0,
                        state: e,
                        seqid: None,
                    }],
                    keyslots: Vec::new(),
                    notes: vec!["LUKS1 has no backup header: the volume cannot be unlocked".into()],
                }),
            }
        }
        _ => info2(src),
    }
}

/// Unlock the LUKS volume in `src` with `key` (each active key slot tried
/// once).
pub fn unlock<R: Read + Seek>(src: &mut Source<R>, key: &Key) -> Result<Volume, Error> {
    match detect(src) {
        Some(Scheme::Luks1) => match read1(src) {
            Some(Ok(h)) => unlock1(src, &h, key),
            Some(Err(e)) => Err(Error::Damaged(format!("LUKS1 header {e}"))),
            None => Err(Error::Damaged("no LUKS header".into())),
        },
        Some(_) => unlock2(src, key),
        None => Err(Error::Damaged("no LUKS header".into())),
    }
}

/// Derive a key slot key from a LUKS2 `kdf` object (test volumes).
#[doc(hidden)]
pub fn derive_kdf_json(kdf: &Value, pw: &[u8], n: usize) -> Vec<u8> {
    let k = Kdf2::parse(kdf).unwrap();
    let mut o = vec![0u8; n];
    k.derive(pw, &mut o).unwrap();
    o
}
