// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only decrypted views of encrypted volumes, opened with a key the user
//! supplies: LUKS1 and LUKS2 ([`luks`]), VeraCrypt and TrueCrypt ([`vera`]),
//! BitLocker ([`bitlocker`]).
//!
//! A [`view::Source`] is the encrypted volume inside an image (a byte range of
//! any `Read + Seek`, with the areas that were never rescued); [`info`] says
//! what it is without any key; [`unlock`] tries the one key it is given and
//! returns a [`view::Volume`]; [`view::View`] puts the two together as a
//! `Read + Seek` of the decrypted bytes plus their bad ranges, which is what
//! `drivesalvage-discfs`'s `DiscImage` and the disk file system readers take.
//!
//! What is never done: no password lists, no guessing, no brute force, no key
//! recovery. Each key the caller supplies is tried once against each key slot
//! or protector the volume itself lists (as the formats intend). Secrets live
//! in zeroizing buffers and never appear in errors, [`Info`] or [`Unlocked`].
//!
//! Provenance: original code (the shared types and the dispatch); each module
//! names the public format documentation it implements.

pub mod bitlocker;
pub mod cipher;
pub mod hash;
pub mod luks;
pub mod testkit;
pub mod vera;
pub mod view;

#[cfg(test)]
mod bitlocker_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vera_tests;

use std::io::{Read, Seek};

use serde::Serialize;

pub use view::{Region, RegionKind, Source, SrcError, View, Volume};

use hash::SecretBytes;

/// Which encryption format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    /// LUKS version 1.
    Luks1,
    /// LUKS version 2.
    Luks2,
    /// VeraCrypt ("VERA" header).
    #[serde(rename = "veracrypt")]
    VeraCrypt,
    /// TrueCrypt ("TRUE" header).
    #[serde(rename = "truecrypt")]
    TrueCrypt,
    /// BitLocker (Windows 7 and later, BitLocker To Go).
    #[serde(rename = "bitlocker")]
    BitLocker,
}

impl Scheme {
    /// Human name.
    pub fn name(self) -> &'static str {
        match self {
            Scheme::Luks1 => "LUKS1",
            Scheme::Luks2 => "LUKS2",
            Scheme::VeraCrypt => "VeraCrypt",
            Scheme::TrueCrypt => "TrueCrypt",
            Scheme::BitLocker => "BitLocker",
        }
    }
}

/// One copy of the volume's header or metadata, and its state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeaderCopy {
    /// `primary`, `secondary`, `metadata 1` ...
    pub name: String,
    /// Byte offset in the volume.
    pub offset: u64,
    /// `ok`, or what is wrong with it.
    pub state: String,
    /// Sequence number / version, when the format has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seqid: Option<u64>,
}

impl HeaderCopy {
    /// Whether the copy is usable.
    pub fn ok(&self) -> bool {
        self.state == "ok"
    }
}

/// A key slot (LUKS) or key protector (BitLocker), without secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Slot {
    /// Slot number or protector id.
    pub id: String,
    /// What unlocks it: `passphrase or key file`, `recovery password`, ...
    pub kind: String,
    /// `active`, `inactive`, or what is wrong with it.
    pub state: String,
    /// Key derivation, e.g. `pbkdf2-sha256 (1000 iterations)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kdf: Option<String>,
}

/// What an encrypted volume is, read without a key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Info {
    /// The format.
    pub scheme: Scheme,
    /// Format version, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// Volume UUID or GUID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Label or description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Data cipher, e.g. `aes-xts-plain64`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cipher: Option<String>,
    /// Volume key size in bits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_bits: Option<u32>,
    /// Encryption sector size in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sector_size: Option<u32>,
    /// Where the encrypted data starts in the volume (bytes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_offset: Option<u64>,
    /// Decrypted size in bytes, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_size: Option<u64>,
    /// Header / metadata copies and their state.
    pub headers: Vec<HeaderCopy>,
    /// Key slots or protectors.
    pub keyslots: Vec<Slot>,
    /// Further facts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// What was unlocked (no secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unlocked {
    /// The format.
    pub scheme: Scheme,
    /// Data cipher.
    pub cipher: String,
    /// Volume key size in bits (all layers of a cascade).
    pub key_bits: u32,
    /// Encryption sector size.
    pub sector_size: u32,
    /// Where the decrypted volume's data starts in the source (bytes).
    pub data_offset: u64,
    /// Decrypted size.
    pub size: u64,
    /// Which header copy opened (`primary`, `secondary`, `hidden`, ...).
    pub header: String,
    /// Which key slot or protector the key opened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyslot: Option<String>,
    /// Key derivation that matched (VeraCrypt: the PRF).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kdf: Option<String>,
    /// Further facts (damaged copies passed over, partial encryption ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// What the key is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// A password or passphrase (typed, or one line on stdin).
    Password,
    /// The contents of a key file (LUKS key file, BitLocker .BEK startup key,
    /// VeraCrypt keyfile).
    KeyFile,
}

/// A key the user supplied. Zeroed when dropped; never printed.
pub struct Key {
    bytes: SecretBytes,
    kind: KeyKind,
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Key({:?}, <redacted>)", self.kind)
    }
}

impl Key {
    /// A password. `bytes` is taken over (and zeroed when the key is dropped).
    pub fn password(bytes: Vec<u8>) -> Key {
        Key {
            bytes: SecretBytes::new(bytes),
            kind: KeyKind::Password,
        }
    }

    /// A key file's contents.
    pub fn key_file(bytes: Vec<u8>) -> Key {
        Key {
            bytes: SecretBytes::new(bytes),
            kind: KeyKind::KeyFile,
        }
    }

    /// What the key is.
    pub fn kind(&self) -> KeyKind {
        self.kind
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The key's bytes, for other readers of user-keyed formats in this
    /// workspace (Acronis backups). Never print or store them.
    pub fn expose(&self) -> &[u8] {
        &self.bytes
    }
}

/// Options for formats that need more than the key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// VeraCrypt PIM (personal iterations multiplier); `None` or 0: default.
    pub pim: Option<u32>,
    /// Open a TrueCrypt volume (its own header magic and iteration counts).
    pub truecrypt: bool,
    /// VeraCrypt: try only this PRF (faster; default: all of them).
    pub prf: Option<vera::Prf>,
    /// VeraCrypt: the volume is a system-encrypted drive or partition.
    pub system: bool,
}

/// Why a volume did not unlock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The key does not open any key slot / header copy that could be read.
    WrongKey(String),
    /// A feature of the volume that drivesalvage does not read.
    Unsupported(String),
    /// The metadata needed is damaged or unreadable.
    Damaged(String),
    /// I/O.
    Io(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::WrongKey(s) => write!(f, "the key does not unlock this volume: {s}"),
            Error::Unsupported(s) => write!(f, "not supported: {s}"),
            Error::Damaged(s) => write!(f, "cannot unlock, metadata damaged: {s}"),
            Error::Io(s) => write!(f, "read error: {s}"),
        }
    }
}

impl std::error::Error for Error {}

/// Which format has a header in `src` (LUKS, BitLocker). VeraCrypt and
/// TrueCrypt volumes are indistinguishable from random data without the
/// key, so they are never detected here.
pub fn detect<R: Read + Seek>(src: &mut Source<R>) -> Option<Scheme> {
    luks::detect(src).or_else(|| bitlocker::detect(src).then_some(Scheme::BitLocker))
}

/// What `src` is, read without a key; `None` when no LUKS or BitLocker header
/// (primary or backup) is found.
pub fn info<R: Read + Seek>(src: &mut Source<R>) -> Option<Info> {
    if let Some(i) = luks::info(src) {
        return Some(i);
    }
    bitlocker::info(src)
}

/// Unlock `src` with `key`: LUKS and BitLocker by their headers; anything
/// else is tried as VeraCrypt (or TrueCrypt with [`Options::truecrypt`]).
pub fn unlock<R: Read + Seek>(
    src: &mut Source<R>,
    key: &Key,
    opts: &Options,
) -> Result<Volume, Error> {
    match detect(src) {
        Some(Scheme::Luks1 | Scheme::Luks2) => luks::unlock(src, key),
        Some(Scheme::BitLocker) => bitlocker::unlock(src, key),
        _ => vera::unlock(src, key, opts),
    }
}

/// [`unlock`] and wrap the result as a decrypted [`View`]. On failure the
/// source is handed back with the error.
pub fn open<R: Read + Seek>(
    mut src: Source<R>,
    key: &Key,
    opts: &Options,
) -> Result<View<R>, (Error, Source<R>)> {
    match unlock(&mut src, key, opts) {
        Ok(v) => Ok(View::new(src, v)),
        Err(e) => Err((e, src)),
    }
}

/// Bytes of a NUL-padded string field.
pub(crate) fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim().to_string()
}

pub(crate) fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

pub(crate) fn be64(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_be_bytes(a)
}

#[allow(dead_code)]
pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

#[allow(dead_code)]
pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

#[allow(dead_code)]
pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}
