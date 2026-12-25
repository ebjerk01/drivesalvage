// SPDX-License-Identifier: GPL-3.0-or-later
//! BitLocker (Windows 7 and later volumes, BitLocker To Go), opened with the
//! user's recovery password, user password, .BEK startup key file, or the
//! clear key a volume with suspended protection stores.
//!
//! What is never done: no guessing of passwords or recovery passwords, no
//! TPM emulation, no key recovery from memory or hibernation files. Each
//! protector of the kind the key is for is tried once.
//!
//! Provenance: original code written from public documentation only:
//! - Joachim Metz, "BitLocker Drive Encryption (BDE) format" (libyal
//!   documentation, the format document only): volume header signatures and
//!   identifiers, FVE metadata block and header, metadata entries and value
//!   types, key protectors, AES-CCM encrypted keys, password and recovery
//!   password key stretching, the startup key (.BEK) file, encryption
//!   methods and the sector IV.
//! - Microsoft, "BitLocker recovery guide" and "BitLocker overview"
//!   (learn.microsoft.com): the 48-digit recovery password in eight groups of
//!   six digits, each divisible by 11; protector kinds.
//! - Niels Ferguson, "AES-CBC + Elephant diffuser: A Disk Encryption
//!   Algorithm for Windows Vista" (Microsoft, August 2006): the sector key
//!   and diffusers A and B.
//! - Black-box observation of cryptsetup 2.8 activating cryptsetup's public
//!   BitLocker test images (the dm-crypt table it loads): which areas of the
//!   volume read as zeros and that the relocated volume header is decrypted
//!   with the IV of where it is stored.

use std::collections::HashMap;
use std::io::{Read, Seek};

use ccm::aead::generic_array::GenericArray;
use ccm::aead::{AeadInPlace, KeyInit};
use ccm::consts::{U12, U16};
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

use crate::cipher::{Algo, Blk, IvGen, SectorCipher};
use crate::hash::{secret, SecretBytes};
use crate::view::{Region, RegionKind, Source, Volume};
use crate::{le16, le32, le64, Error, HeaderCopy, Info, Key, KeyKind, Scheme, Slot, Unlocked};

/// Volume header and FVE metadata block signature.
pub const SIG: &[u8; 8] = b"-FVE-FS-";
/// BitLocker To Go volume header OEM name (a FAT32 boot sector).
pub const TOGO_OEM: &[u8; 8] = b"MSWIN4.1";
/// BitLocker identifier GUID as stored on disk.
pub const GUID: [u8; 16] = [
    0x3b, 0xd6, 0x67, 0x49, 0x29, 0x2e, 0xd8, 0x4a, 0x83, 0x99, 0xf6, 0xa3, 0x39, 0xe3, 0xd0, 0x01,
];
/// BitLocker identifier GUID of "used disk space only" volumes.
pub const GUID_USED_ONLY: [u8; 16] = [
    0x3b, 0x4d, 0xa8, 0x92, 0x80, 0xdd, 0x0e, 0x4d, 0x9e, 0x4e, 0xb1, 0xe3, 0x28, 0x4e, 0xae, 0xd8,
];
/// Bytes each FVE metadata block occupies (read as zeros when decrypted).
pub const META_AREA: u64 = 0x10000;
/// Rounds of the SHA-256 key stretch.
pub const STRETCH_ROUNDS: u64 = 0x10_0000;

const MAX_DEPTH: usize = 4;
/// Protector kinds (the VMK entry's protection type).
pub const PROT_CLEAR: u16 = 0x0000;
/// TPM only.
pub const PROT_TPM: u16 = 0x0100;
/// Startup key (.BEK file).
pub const PROT_STARTUP: u16 = 0x0200;
/// TPM and PIN.
pub const PROT_TPM_PIN: u16 = 0x0500;
/// Recovery password.
pub const PROT_RECOVERY: u16 = 0x0800;
/// User password.
pub const PROT_PASSWORD: u16 = 0x2000;

fn prot_name(p: u16) -> String {
    match p {
        PROT_CLEAR => "clear key (protection suspended)".into(),
        PROT_TPM => "TPM".into(),
        PROT_STARTUP => "startup key (.BEK file)".into(),
        0x0300 => "TPM and startup key".into(),
        0x0400 => "TPM, PIN and startup key".into(),
        PROT_TPM_PIN => "TPM and PIN".into(),
        PROT_RECOVERY => "recovery password".into(),
        0x1000 => "smart card / certificate".into(),
        PROT_PASSWORD => "password".into(),
        p => format!("unknown protector 0x{p:04x}"),
    }
}

/// The volume header (boot sector) fields.
#[derive(Debug, Clone)]
struct Boot {
    togo: bool,
    used_only: bool,
    vista: bool,
    bps: u32,
    meta: [u64; 3],
}

fn boot<R: Read + Seek>(src: &mut Source<R>) -> Option<Boot> {
    let d = src.read(0, 512).ok()?;
    let (togo, at) = if &d[3..11] == SIG {
        (false, 160)
    } else if &d[3..11] == TOGO_OEM {
        (true, 424)
    } else {
        return None;
    };
    let id = &d[at..at + 16];
    let used_only = id == GUID_USED_ONLY;
    if id != GUID && !used_only {
        if togo {
            return None;
        }
        // "-FVE-FS-" without the identifier: Windows Vista.
        return Some(Boot {
            togo,
            used_only,
            vista: true,
            bps: 512,
            meta: [0; 3],
        });
    }
    let bps = u32::from(le16(&d, 11));
    let bps = if bps.is_power_of_two() && (512..=4096).contains(&bps) {
        bps
    } else {
        512
    };
    Some(Boot {
        togo,
        used_only,
        vista: false,
        bps,
        meta: [le64(&d, at + 16), le64(&d, at + 24), le64(&d, at + 32)],
    })
}

/// Whether `src` has a BitLocker volume header.
pub fn detect<R: Read + Seek>(src: &mut Source<R>) -> bool {
    boot(src).is_some()
}

/// One metadata entry.
#[derive(Debug, Clone)]
struct Entry {
    etype: u16,
    vtype: u16,
    data: Vec<u8>,
}

fn entries(b: &[u8], depth: usize) -> Result<Vec<Entry>, String> {
    if depth > MAX_DEPTH {
        return Err("metadata entries nested too deeply".into());
    }
    let mut out = Vec::new();
    let mut p = 0;
    while p + 8 <= b.len() {
        let size = le16(b, p) as usize;
        if size == 0 {
            break;
        }
        if size < 8 || p + size > b.len() {
            return Err(format!("metadata entry at +{p} has a bad size {size}"));
        }
        out.push(Entry {
            etype: le16(b, p + 2),
            vtype: le16(b, p + 4),
            data: b[p + 8..p + size].to_vec(),
        });
        p += size;
    }
    Ok(out)
}

/// A key protector (VMK entry).
#[derive(Debug, Clone)]
struct Protector {
    guid: [u8; 16],
    kind: u16,
    /// Stretch-key salt (password, recovery password).
    salt: Option<[u8; 16]>,
    /// AES-CCM encrypted entries directly in the protector (one holds the
    /// VMK).
    ccm: Vec<Vec<u8>>,
    /// Clear key (protection suspended).
    clear: Option<Vec<u8>>,
}

fn protector(data: &[u8]) -> Result<Protector, String> {
    if data.len() < 28 {
        return Err("short key protector entry".into());
    }
    let mut guid = [0u8; 16];
    guid.copy_from_slice(&data[..16]);
    let mut p = Protector {
        guid,
        kind: le16(data, 26),
        salt: None,
        ccm: Vec::new(),
        clear: None,
    };
    for e in entries(&data[28..], 1)? {
        match e.vtype {
            3 if e.data.len() >= 20 => {
                let mut s = [0u8; 16];
                s.copy_from_slice(&e.data[4..20]);
                p.salt = Some(s);
            }
            5 if e.data.len() > 28 => p.ccm.push(e.data),
            1 if e.data.len() > 4 => p.clear = Some(e.data[4..].to_vec()),
            _ => {}
        }
    }
    Ok(p)
}

/// One parsed FVE metadata block.
#[derive(Debug, Clone)]
struct Meta {
    state: u16,
    enc_size: u64,
    hdr_sectors: u32,
    meta: [u64; 3],
    vh: u64,
    guid: [u8; 16],
    method: u16,
    description: Option<String>,
    protectors: Vec<Protector>,
    fvek: Option<Vec<u8>>,
}

fn meta<R: Read + Seek>(src: &mut Source<R>, off: u64) -> Result<Meta, String> {
    if off == 0 || off >= src.len() {
        return Err(format!("offset {off} is outside the volume"));
    }
    let n = (src.len() - off).min(META_AREA) as usize;
    if n < 112 {
        return Err("truncated".into());
    }
    let b = src.read(off, n).map_err(|e| e.to_string())?;
    if &b[..8] != SIG {
        return Err("no metadata signature".into());
    }
    let version = le16(&b, 10);
    if version != 2 {
        return Err(format!("metadata block version {version}"));
    }
    let h = &b[64..];
    let size = le32(h, 0) as usize;
    if le32(h, 4) != 1 || le32(h, 8) != 48 || size < 48 || 64 + size > b.len() {
        return Err("bad metadata header".into());
    }
    let mut guid = [0u8; 16];
    guid.copy_from_slice(&h[16..32]);
    let mut m = Meta {
        state: le16(&b, 12),
        enc_size: le64(&b, 16),
        hdr_sectors: le32(&b, 28),
        meta: [le64(&b, 32), le64(&b, 40), le64(&b, 48)],
        vh: le64(&b, 56),
        guid,
        method: le16(h, 36),
        description: None,
        protectors: Vec::new(),
        fvek: None,
    };
    for e in entries(&h[48..size], 0)? {
        match (e.etype, e.vtype) {
            (0x0002, 8) => m.protectors.push(protector(&e.data)?),
            (0x0003, 5) if e.data.len() > 28 => m.fvek = Some(e.data),
            (0x0007, 2) => m.description = Some(utf16(&e.data)),
            _ => {}
        }
    }
    Ok(m)
}

fn utf16(b: &[u8]) -> String {
    let w: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&w)
}

/// A GUID as text (the first three fields little-endian).
pub fn guid_text(g: &[u8]) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{}",
        le32(g, 0),
        le16(g, 4),
        le16(g, 6),
        g[8],
        g[9],
        g[10..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

/// Cipher name, key bits, from the encryption method.
fn method_name(m: u16) -> Option<(&'static str, u32)> {
    Some(match m {
        0x8000 => ("aes-cbc-elephant", 128),
        0x8001 => ("aes-cbc-elephant", 256),
        0x8002 => ("aes-cbc", 128),
        0x8003 => ("aes-cbc", 256),
        0x8004 => ("aes-xts", 256),
        0x8005 => ("aes-xts", 512),
        _ => return None,
    })
}

struct Parsed {
    boot: Boot,
    copies: Vec<(u64, Result<Meta, String>)>,
}

impl Parsed {
    fn best(&self) -> Option<&Meta> {
        self.copies.iter().find_map(|(_, m)| m.as_ref().ok())
    }
}

fn parse<R: Read + Seek>(src: &mut Source<R>) -> Option<Parsed> {
    let boot = boot(src)?;
    let mut copies = Vec::new();
    if !boot.vista {
        for &o in &boot.meta {
            copies.push((o, meta(src, o)));
        }
        // The boot sector's offsets may be damaged: the blocks also list
        // each other.
        let more: Vec<u64> = copies
            .iter()
            .filter_map(|(_, m)| m.as_ref().ok())
            .flat_map(|m| m.meta)
            .collect();
        for o in more {
            if !copies.iter().any(|(c, _)| *c == o) && copies.len() < 6 {
                copies.push((o, meta(src, o)));
            }
        }
    }
    Some(Parsed { boot, copies })
}

/// What the BitLocker volume is.
pub fn info<R: Read + Seek>(src: &mut Source<R>) -> Option<Info> {
    let p = parse(src)?;
    let mut notes = Vec::new();
    if p.boot.vista {
        notes.push("Windows Vista BitLocker volume (not supported)".into());
    }
    if p.boot.togo {
        notes.push("BitLocker To Go".into());
    }
    if p.boot.used_only {
        notes.push("used disk space only encryption (free space was never encrypted)".into());
    }
    let headers = p
        .copies
        .iter()
        .enumerate()
        .map(|(i, (o, m))| HeaderCopy {
            name: format!("metadata {}", i + 1),
            offset: *o,
            state: match m {
                Ok(_) => "ok".into(),
                Err(e) => e.clone(),
            },
            seqid: None,
        })
        .collect();
    let mut i = Info {
        scheme: Scheme::BitLocker,
        version: Some(if p.boot.vista { 1 } else { 2 }),
        uuid: None,
        label: None,
        cipher: None,
        key_bits: None,
        sector_size: Some(p.boot.bps),
        data_offset: Some(0),
        data_size: Some(src.len()),
        headers,
        keyslots: Vec::new(),
        notes,
    };
    if let Some(m) = p.best() {
        i.uuid = Some(guid_text(&m.guid));
        i.label = m.description.clone();
        match method_name(m.method) {
            Some((c, b)) => {
                i.cipher = Some(c.into());
                i.key_bits = Some(b);
            }
            None => i
                .notes
                .push(format!("unknown encryption method 0x{:04x}", m.method)),
        }
        if m.state != 4 {
            i.notes.push(format!(
                "conversion state {} (encryption or decryption not finished: parts of the volume may be stored unencrypted)",
                m.state
            ));
        }
        if m.vh != 0 {
            let n = u64::from(m.hdr_sectors) * u64::from(p.boot.bps);
            i.headers.push(HeaderCopy {
                name: "relocated volume header".into(),
                offset: m.vh,
                state: if src.readable(m.vh, n) {
                    "ok".into()
                } else {
                    "unreadable (the file system's first sectors read as zeros)".into()
                },
                seqid: None,
            });
        }
        for pr in &m.protectors {
            i.keyslots.push(Slot {
                id: guid_text(&pr.guid),
                kind: prot_name(pr.kind),
                state: "active".into(),
                kdf: matches!(pr.kind, PROT_PASSWORD | PROT_RECOVERY)
                    .then(|| format!("sha256 stretch ({STRETCH_ROUNDS} rounds)")),
            });
        }
        if m.protectors.iter().any(|p| p.kind == PROT_CLEAR) {
            i.notes
                .push("protection is suspended: the volume opens without its password".into());
        }
    }
    Some(i)
}

/// AES-256-CCM with a 12-byte nonce and 16-byte tag, as BitLocker stores
/// encrypted keys: nonce (12) | tag (16) | ciphertext. `None` when the tag
/// does not match (wrong key or damaged entry).
pub fn ccm_open(key: &[u8], data: &[u8]) -> Option<SecretBytes> {
    if key.len() != 32 || data.len() <= 28 {
        return None;
    }
    let c = ccm::Ccm::<aes::Aes256, U16, U12>::new_from_slice(key).ok()?;
    let mut buf = SecretBytes::new(data[28..].to_vec());
    c.decrypt_in_place_detached(
        GenericArray::from_slice(&data[..12]),
        &[],
        &mut buf,
        GenericArray::from_slice(&data[12..28]),
    )
    .ok()?;
    Some(buf)
}

/// [`ccm_open`] in the other direction (test volumes).
pub fn ccm_seal(key: &[u8], nonce: &[u8; 12], plain: &[u8]) -> Vec<u8> {
    let c = ccm::Ccm::<aes::Aes256, U16, U12>::new_from_slice(key).expect("32-byte key");
    let mut buf = plain.to_vec();
    let tag = c
        .encrypt_in_place_detached(GenericArray::from_slice(nonce), &[], &mut buf)
        .expect("ccm");
    let mut out = nonce.to_vec();
    out.extend_from_slice(&tag);
    out.extend_from_slice(&buf);
    out
}

/// The key inside a decrypted key blob (size, version, method, key).
fn blob_key(b: &[u8]) -> Option<&[u8]> {
    if b.len() <= 12 {
        return None;
    }
    let size = le16(b, 0) as usize;
    let end = if (13..=b.len()).contains(&size) {
        size
    } else {
        b.len()
    };
    Some(&b[12..end])
}

/// The SHA-256 key stretch of a password or recovery password hash.
pub fn stretch(initial: &[u8; 32], salt: &[u8; 16]) -> SecretBytes {
    let mut st = [0u8; 88];
    st[32..64].copy_from_slice(initial);
    st[64..80].copy_from_slice(salt);
    for i in 0..STRETCH_ROUNDS {
        st[80..88].copy_from_slice(&i.to_le_bytes());
        let h = Sha256::digest(st);
        st[..32].copy_from_slice(&h);
    }
    let mut out = secret(32);
    out.copy_from_slice(&st[..32]);
    st.zeroize();
    out
}

/// A recovery password (`123456-...`, eight groups of six digits, each
/// divisible by 11) as its 16-byte key. `Ok(None)`: not shaped like one.
pub fn recovery_key(text: &[u8]) -> Result<Option<SecretBytes>, String> {
    let digits: Vec<u8> = text
        .iter()
        .copied()
        .filter(|c| !matches!(c, b'-' | b' ' | b'\t'))
        .collect();
    if digits.len() != 48 || !digits.iter().all(u8::is_ascii_digit) {
        return Ok(None);
    }
    let mut out = secret(16);
    for (g, c) in digits.chunks(6).enumerate() {
        let v = c.iter().fold(0u32, |a, &d| a * 10 + u32::from(d - b'0'));
        if v % 11 != 0 || v / 11 > 0xffff {
            return Err(format!(
                "this is not a valid BitLocker recovery password: group {} fails its check (typing error?)",
                g + 1
            ));
        }
        out[g * 2..g * 2 + 2].copy_from_slice(&((v / 11) as u16).to_le_bytes());
    }
    Ok(Some(out))
}

/// Find the one recovery password in a text file (UTF-8 or UTF-16), such as
/// the recovery key file Windows saves.
fn recovery_in_text(b: &[u8]) -> Result<Option<SecretBytes>, String> {
    let utf16 = b.starts_with(&[0xff, 0xfe])
        || (b.len() >= 4
            && b.iter().skip(1).step_by(2).filter(|&&c| c == 0).count() * 2 > b.len() / 2);
    let text: Vec<u8> = if utf16 {
        b.as_chunks::<2>()
            .0
            .iter()
            .map(|c| if c[1] == 0 { c[0] } else { b'?' })
            .collect()
    } else {
        b.to_vec()
    };
    let mut found: Vec<SecretBytes> = Vec::new();
    let mut i = 0;
    while i + 55 <= text.len() {
        let w = &text[i..i + 55];
        let shaped = w.iter().enumerate().all(|(k, &c)| {
            if k % 7 == 6 {
                c == b'-'
            } else {
                c.is_ascii_digit()
            }
        });
        let left = i == 0 || !text[i - 1].is_ascii_digit();
        let right = i + 55 == text.len() || !text[i + 55].is_ascii_digit();
        if shaped && left && right {
            if let Some(k) = recovery_key(w)? {
                if !found.iter().any(|f| f[..] == k[..]) {
                    found.push(k);
                }
            }
            i += 55;
        } else {
            i += 1;
        }
    }
    let mut text = text;
    text.zeroize();
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        _ => Err("the key file holds more than one recovery password; give the right one with --password-stdin".into()),
    }
}

/// A .BEK startup key file: its key identifier and 32-byte key.
fn bek(b: &[u8]) -> Option<([u8; 16], SecretBytes)> {
    if b.len() < 56 || le32(b, 4) != 1 || le32(b, 8) != 48 {
        return None;
    }
    let size = (le32(b, 0) as usize).min(b.len());
    for e in entries(b.get(48..size)?, 0).ok()? {
        if e.vtype != 9 || e.data.len() < 24 {
            continue;
        }
        let mut id = [0u8; 16];
        id.copy_from_slice(&e.data[..16]);
        for k in entries(&e.data[24..], 1).ok()? {
            if k.vtype == 1 && k.data.len() == 36 {
                let mut key = secret(32);
                key.copy_from_slice(&k.data[4..36]);
                return Some((id, key));
            }
        }
    }
    None
}

/// What the user's key is, for BitLocker.
enum Cred {
    /// SHA-256 of the 16-byte recovery key.
    Recovery(SecretBytes),
    /// SHA-256(SHA-256(UTF-16LE password)).
    Password(SecretBytes),
    /// A startup key.
    Startup([u8; 16], SecretBytes),
}

impl Cred {
    fn kind(&self) -> u16 {
        match self {
            Cred::Recovery(_) => PROT_RECOVERY,
            Cred::Password(_) => PROT_PASSWORD,
            Cred::Startup(..) => PROT_STARTUP,
        }
    }
}

fn sha256(b: &[u8]) -> SecretBytes {
    let mut out = secret(32);
    out.copy_from_slice(&Sha256::digest(b));
    out
}

fn cred(key: &Key) -> Result<Cred, Error> {
    let b = key.bytes();
    match key.kind() {
        KeyKind::Password => {
            if let Some(k) = recovery_key(b).map_err(Error::WrongKey)? {
                return Ok(Cred::Recovery(sha256(&k)));
            }
            let s = std::str::from_utf8(b).map_err(|_| {
                Error::WrongKey("a BitLocker password must be valid UTF-8 text".into())
            })?;
            let mut w: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let h = sha256(&w);
            w.zeroize();
            Ok(Cred::Password(sha256(&h)))
        }
        KeyKind::KeyFile => {
            if let Some((id, k)) = bek(b) {
                return Ok(Cred::Startup(id, k));
            }
            match recovery_in_text(b).map_err(Error::WrongKey)? {
                Some(k) => Ok(Cred::Recovery(sha256(&k))),
                None => Err(Error::WrongKey(
                    "the key file is neither a .BEK startup key nor a text file with a recovery password"
                        .into(),
                )),
            }
        }
    }
}

/// Unlock a BitLocker volume.
pub fn unlock<R: Read + Seek>(src: &mut Source<R>, key: &Key) -> Result<Volume, Error> {
    let p = parse(src).ok_or_else(|| Error::Damaged("no BitLocker volume header".into()))?;
    if p.boot.vista {
        return Err(Error::Unsupported(
            "BitLocker volumes made by Windows Vista".into(),
        ));
    }
    let mut notes: Vec<String> = p
        .copies
        .iter()
        .enumerate()
        .filter_map(|(i, (o, m))| {
            m.as_ref()
                .err()
                .map(|e| format!("metadata {} at {o} passed over: {e}", i + 1))
        })
        .collect();
    if p.best().is_none() {
        return Err(Error::Damaged(format!(
            "no readable FVE metadata block ({})",
            notes.join("; ")
        )));
    }
    let cred = cred(key)?;
    // Each protector is tried once per distinct stored copy of it, each
    // stretch computed once per salt.
    let mut stretched: HashMap<[u8; 16], SecretBytes> = HashMap::new();
    let mut tried: Vec<Vec<u8>> = Vec::new();
    let mut n_tried = 0usize;
    let mut opened: Option<(SecretBytes, &Meta, &Protector)> = None;
    'copies: for (_, m) in &p.copies {
        let Ok(m) = m else { continue };
        // A clear key first: the volume does not need the user's key.
        for pr in m.protectors.iter().filter(|p| p.kind == PROT_CLEAR) {
            let Some(ck) = &pr.clear else { continue };
            for c in &pr.ccm {
                if let Some(v) = ccm_open(ck, c) {
                    opened = Some((v, m, pr));
                    break 'copies;
                }
            }
        }
        for pr in m.protectors.iter().filter(|p| p.kind == cred.kind()) {
            if let Cred::Startup(id, _) = &cred {
                // A startup key belongs to the protector with its id (when
                // there is one).
                if pr.guid != *id && m.protectors.iter().any(|q| q.guid == *id) {
                    continue;
                }
            }
            let k: &[u8] = match &cred {
                Cred::Startup(_, k) => k,
                Cred::Recovery(init) | Cred::Password(init) => {
                    let Some(salt) = pr.salt else { continue };
                    let init: &[u8; 32] = init[..].try_into().expect("32");
                    stretched
                        .entry(salt)
                        .or_insert_with(|| stretch(init, &salt))
                }
            };
            for c in &pr.ccm {
                if tried.contains(c) {
                    continue;
                }
                tried.push(c.clone());
                n_tried += 1;
                if let Some(v) = ccm_open(k, c) {
                    opened = Some((v, m, pr));
                    break 'copies;
                }
            }
        }
    }
    drop(stretched);
    let Some((vmk_blob, m, pr)) = opened else {
        let what = prot_name(cred.kind());
        let m = p.best().expect("checked");
        let have = m
            .protectors
            .iter()
            .filter(|p| p.kind == cred.kind())
            .count();
        if have == 0 {
            let kinds: Vec<String> = m.protectors.iter().map(|p| prot_name(p.kind)).collect();
            return Err(Error::WrongKey(format!(
                "the key is a {what}, and this volume has no {what} protector (it has: {})",
                kinds.join(", ")
            )));
        }
        return Err(Error::WrongKey(format!(
            "tried the {what} once against each of {have} {what} protector(s) ({n_tried} stored copies)"
        )));
    };
    let vmk = blob_key(&vmk_blob)
        .filter(|k| k.len() >= 32)
        .ok_or_else(|| Error::Damaged("the decrypted volume master key is malformed".into()))?;
    // The FVEK: from the copy that opened, else any other copy.
    let fvek_blob = std::iter::once(m)
        .chain(p.copies.iter().filter_map(|(_, c)| c.as_ref().ok()))
        .filter_map(|c| c.fvek.as_ref())
        .find_map(|f| ccm_open(&vmk[..32], f))
        .ok_or_else(|| {
            Error::Damaged("the volume master key opened but no copy of the FVEK decrypts".into())
        })?;
    let fvek = blob_key(&fvek_blob)
        .ok_or_else(|| Error::Damaged("the decrypted FVEK is malformed".into()))?;
    let method = if method_name(m.method).is_some() {
        m.method
    } else {
        le16(&fvek_blob, 8)
    };
    let (cname, bits) = method_name(method)
        .ok_or_else(|| Error::Unsupported(format!("encryption method 0x{method:04x}")))?;
    let bps = u64::from(p.boot.bps);
    let need = |n: usize| {
        if fvek.len() < n {
            Err(Error::Damaged(format!(
                "the FVEK has {} bytes, the method needs {n}",
                fvek.len()
            )))
        } else {
            Ok(())
        }
    };
    let aes = |k: &[u8]| Blk::new(Algo::Aes, k).map_err(Error::Damaged);
    let (cipher, xts) = match method {
        0x8000 | 0x8001 => {
            let n = if method == 0x8000 { 16 } else { 32 };
            need(32 + n)?;
            (
                SectorCipher::BitLockerCbc {
                    k: aes(&fvek[..n])?,
                    elephant: Some(aes(&fvek[32..32 + n])?),
                },
                false,
            )
        }
        0x8002 | 0x8003 => {
            let n = if method == 0x8002 { 16 } else { 32 };
            need(n)?;
            (
                SectorCipher::BitLockerCbc {
                    k: aes(&fvek[..n])?,
                    elephant: None,
                },
                false,
            )
        }
        _ => {
            let n = if method == 0x8004 { 16 } else { 32 };
            need(2 * n)?;
            (
                SectorCipher::Xts {
                    k1: aes(&fvek[..n])?,
                    k2: aes(&fvek[n..2 * n])?,
                    iv: IvGen::Plain64,
                },
                true,
            )
        }
    };
    let regions = layout(src.len(), m, bps, xts)?;
    if p.boot.used_only {
        notes.push("used disk space only encryption: free space reads as noise".into());
    }
    if m.state != 4 {
        notes.push(format!(
            "conversion state {}: encryption or decryption was not finished, parts may not decrypt",
            m.state
        ));
    }
    if m.enc_size < src.len() {
        notes.push(format!(
            "only the first {} bytes are encrypted; the rest is read as stored",
            m.enc_size
        ));
    }
    let keyslot = format!("{} {}", prot_name(pr.kind), guid_text(&pr.guid));
    Ok(Volume {
        info: Unlocked {
            scheme: Scheme::BitLocker,
            cipher: cname.into(),
            key_bits: bits,
            sector_size: p.boot.bps,
            data_offset: 0,
            size: src.len(),
            header: "FVE metadata".into(),
            keyslot: Some(keyslot),
            kdf: None,
            notes,
        },
        cipher,
        unit: bps,
        size: src.len(),
        regions,
    })
}

/// The decrypted volume's layout: the relocated volume header decrypted to
/// the start, the metadata blocks and the header's stored copy as zeros,
/// everything else in place (encrypted up to the encrypted size, as stored
/// after it). The IV/tweak of a unit is that of where it is stored: its
/// byte offset (CBC) or `offset / sector size` (XTS).
fn layout(size: u64, m: &Meta, bps: u64, xts: bool) -> Result<Vec<Region>, Error> {
    let hdr = u64::from(m.hdr_sectors) * bps;
    let aligned = |v: u64| v.is_multiple_of(bps);
    if hdr == 0 || hdr > 64 << 20 || !aligned(m.vh) || m.meta.iter().any(|&o| !aligned(o)) {
        return Err(Error::Damaged(format!(
            "implausible layout (volume header copy at {}, {} sectors)",
            m.vh, m.hdr_sectors
        )));
    }
    let crypt = |plain: u64, src: u64, len: u64| Region {
        plain,
        len,
        kind: RegionKind::Crypt {
            src,
            iv: if xts { src / bps } else { src },
            iv_step: if xts { 1 } else { bps },
        },
    };
    // Areas that read as zeros, sorted, clipped, merged.
    let mut zeros: Vec<(u64, u64)> = m
        .meta
        .iter()
        .map(|&o| (o, o + META_AREA))
        .chain(std::iter::once((m.vh, m.vh + hdr)))
        .map(|(a, b)| (a.max(hdr).min(size), b.min(size)))
        .filter(|(a, b)| a < b)
        .collect();
    zeros.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for z in zeros {
        match merged.last_mut() {
            Some(l) if z.0 <= l.1 => l.1 = l.1.max(z.1),
            _ => merged.push(z),
        }
    }
    let mut out = Vec::new();
    let h = hdr.min(size);
    if h > 0 {
        out.push(crypt(0, m.vh, h));
    }
    let enc = m.enc_size.min(size);
    let stored = |a: u64, b: u64, out: &mut Vec<Region>| {
        if a < enc {
            let e = b.min(enc);
            out.push(crypt(a, a, e - a));
        }
        if b > enc {
            let s = a.max(enc);
            out.push(Region {
                plain: s,
                len: b - s,
                kind: RegionKind::Plain { src: s },
            });
        }
    };
    let mut p = h;
    for (a, b) in merged {
        if a > p {
            stored(p, a, &mut out);
        }
        out.push(Region {
            plain: a,
            len: b - a,
            kind: RegionKind::Zero,
        });
        p = b;
    }
    if p < size {
        stored(p, size, &mut out);
    }
    Ok(out)
}

const RA: [u32; 4] = [9, 0, 13, 0];
const RB: [u32; 4] = [0, 10, 0, 25];

fn words(buf: &[u8]) -> Vec<u32> {
    buf.as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn unwords(d: &mut Vec<u32>, buf: &mut [u8]) {
    for (c, w) in buf.as_chunks_mut::<4>().0.iter_mut().zip(d.iter()) {
        c.copy_from_slice(&w.to_le_bytes());
    }
    d.zeroize();
}

/// XOR the sector key `E(K, e(s)) || E(K, e'(s))` over the sector.
fn sector_key(k: &Blk, off: u64, buf: &mut [u8]) {
    let mut ks = [0u8; 32];
    ks[..8].copy_from_slice(&off.to_le_bytes());
    ks[16..24].copy_from_slice(&off.to_le_bytes());
    ks[31] = 128;
    k.encrypt(&mut ks);
    for c in buf.chunks_mut(32) {
        crate::cipher::xor(c, &ks[..c.len()]);
    }
    ks.zeroize();
}

/// Elephant diffuser, decryption direction, after the CBC decryption of the
/// sector stored at byte offset `off`: diffuser B, diffuser A, sector key.
pub fn elephant_decrypt(k: &Blk, off: u64, buf: &mut [u8]) {
    let mut d = words(buf);
    let n = d.len();
    if n >= 8 {
        for i in 0..n * 3 {
            let v = d[(i + 2) % n] ^ d[(i + 5) % n].rotate_left(RB[i % 4]);
            d[i % n] = d[i % n].wrapping_add(v);
        }
        for i in 0..n * 5 {
            let v = d[(i + n - 2) % n] ^ d[(i + n - 5) % n].rotate_left(RA[i % 4]);
            d[i % n] = d[i % n].wrapping_add(v);
        }
    }
    unwords(&mut d, buf);
    sector_key(k, off, buf);
}

/// Elephant diffuser, encryption direction (before CBC).
pub fn elephant_encrypt(k: &Blk, off: u64, buf: &mut [u8]) {
    sector_key(k, off, buf);
    let mut d = words(buf);
    let n = d.len();
    if n >= 8 {
        for i in (0..n * 5).rev() {
            let v = d[(i + n - 2) % n] ^ d[(i + n - 5) % n].rotate_left(RA[i % 4]);
            d[i % n] = d[i % n].wrapping_sub(v);
        }
        for i in (0..n * 3).rev() {
            let v = d[(i + 2) % n] ^ d[(i + 5) % n].rotate_left(RB[i % 4]);
            d[i % n] = d[i % n].wrapping_sub(v);
        }
    }
    unwords(&mut d, buf);
}

/// [`layout`] for test volumes.
#[doc(hidden)]
pub fn test_layout(
    size: u64,
    enc_size: u64,
    hdr_sectors: u32,
    meta: [u64; 3],
    vh: u64,
    bps: u64,
    xts: bool,
) -> Vec<Region> {
    let m = Meta {
        state: 4,
        enc_size,
        hdr_sectors,
        meta,
        vh,
        guid: [0; 16],
        method: 0,
        description: None,
        protectors: Vec::new(),
        fvek: None,
    };
    layout(size, &m, bps, xts).expect("layout")
}
