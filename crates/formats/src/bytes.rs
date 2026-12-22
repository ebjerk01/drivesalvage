// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounds-checked reading of binary control structures (MDS, NRG, CDI footers).
//!
//! Every read returns an error instead of panicking when the data ends early, so
//! a truncated or hostile file is reported, never trusted.
//!
//! Provenance: original code.

use crate::error::FormatError;

/// A cursor over a byte slice, for one named file.
#[derive(Debug, Clone)]
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    name: &'a str,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8], name: &'a str) -> Reader<'a> {
        Reader { data, pos: 0, name }
    }

    /// A reader at byte `pos` of the same data.
    pub(crate) fn at(&self, pos: u64) -> Result<Reader<'a>, FormatError> {
        if pos > self.data.len() as u64 {
            return Err(self.err(format!(
                "offset {pos} is past the end ({} bytes)",
                self.data.len()
            )));
        }
        Ok(Reader {
            data: self.data,
            pos: pos as usize,
            name: self.name,
        })
    }

    pub(crate) fn pos(&self) -> usize {
        self.pos
    }

    pub(crate) fn len(&self) -> usize {
        self.data.len()
    }

    pub(crate) fn err(&self, message: impl Into<String>) -> FormatError {
        FormatError::Parse {
            file: self.name.to_string(),
            line: 0,
            message: message.into(),
        }
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Result<&'a [u8], FormatError> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| {
                self.err(format!(
                    "truncated: {n} bytes needed at offset {}, the data has {}",
                    self.pos,
                    self.data.len()
                ))
            })?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    pub(crate) fn skip(&mut self, n: usize) -> Result<(), FormatError> {
        self.bytes(n).map(|_| ())
    }

    pub(crate) fn u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.bytes(1)?[0])
    }

    fn arr<const N: usize>(&mut self) -> Result<[u8; N], FormatError> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.bytes(N)?);
        Ok(a)
    }

    pub(crate) fn u16le(&mut self) -> Result<u16, FormatError> {
        Ok(u16::from_le_bytes(self.arr()?))
    }

    pub(crate) fn u32le(&mut self) -> Result<u32, FormatError> {
        Ok(u32::from_le_bytes(self.arr()?))
    }

    pub(crate) fn i32le(&mut self) -> Result<i32, FormatError> {
        Ok(i32::from_le_bytes(self.arr()?))
    }

    pub(crate) fn u64le(&mut self) -> Result<u64, FormatError> {
        Ok(u64::from_le_bytes(self.arr()?))
    }

    pub(crate) fn u16be(&mut self) -> Result<u16, FormatError> {
        Ok(u16::from_be_bytes(self.arr()?))
    }

    pub(crate) fn u32be(&mut self) -> Result<u32, FormatError> {
        Ok(u32::from_be_bytes(self.arr()?))
    }

    pub(crate) fn i32be(&mut self) -> Result<i32, FormatError> {
        Ok(i32::from_be_bytes(self.arr()?))
    }

    pub(crate) fn u64be(&mut self) -> Result<u64, FormatError> {
        Ok(u64::from_be_bytes(self.arr()?))
    }
}

/// A NUL-terminated (or unterminated) byte string as text, Latin-1 kept byte for
/// byte.
pub(crate) fn c_string(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    b[..end].iter().map(|&c| c as char).collect()
}

/// A UTF-16LE NUL-terminated string.
pub(crate) fn c_string_utf16le(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds() {
        let d = [1u8, 2, 3, 4, 5];
        let mut r = Reader::new(&d, "x");
        assert_eq!(r.u16le().unwrap(), 0x0201);
        assert_eq!(r.u16be().unwrap(), 0x0304);
        assert!(r.u16le().is_err());
        assert_eq!(r.u8().unwrap(), 5);
        assert!(r.u8().is_err());
        assert!(r.at(6).is_err());
        assert!(r.at(5).unwrap().u8().is_err());
        let mut r = Reader::new(&d, "x");
        assert!(r.bytes(usize::MAX).is_err());
        assert_eq!(c_string(b"ab\0cd"), "ab");
        assert_eq!(c_string_utf16le(b"a\0b\0\0\0c\0"), "ab");
    }
}
