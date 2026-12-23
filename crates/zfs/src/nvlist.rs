// SPDX-License-Identifier: GPL-3.0-or-later
//! XDR-encoded name/value lists: the configuration in every vdev label and
//! the packed nvlists in the MOS.
//!
//! Provenance: written from the "ZFS On-Disk Specification" (Sun
//! Microsystems, 2006), section 1.3.3 (name/value pairs, XDR encoding), RFC
//! 4506 (XDR), and our own hex dumps of labels written by OpenZFS 2.4 (`zpool
//! create` on files, compared with `zdb -l`). Observed layout: a 4-byte header
//! (encoding 1 = XDR, endian), then per list a version and flags word, then
//! pairs of {encoded size, decoded size, name, type, element count, value},
//! ended by two zero words. Nested lists follow their pair's element count;
//! the encoded size spans the whole pair, so unknown types are skipped.
//!
//! Bounds-checked; never panics on hostile input; nesting is limited.

use serde::Serialize;

/// A decoded value.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Value {
    /// `BOOLEAN` (presence only) or `BOOLEAN_VALUE`.
    Bool(bool),
    /// Any unsigned integer type.
    U64(u64),
    /// Any signed integer type.
    I64(i64),
    /// A string.
    Str(String),
    /// A nested list.
    List(NvList),
    /// An array of lists.
    Lists(Vec<NvList>),
    /// An array of unsigned integers.
    U64s(Vec<u64>),
    /// An array of strings.
    Strs(Vec<String>),
    /// A byte array.
    Bytes(Vec<u8>),
    /// A type this reader does not decode (its XDR type code).
    Unknown(u32),
}

/// A list of name/value pairs, in recorded order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NvList {
    /// The pairs.
    pub pairs: Vec<(String, Value)>,
}

impl Serialize for NvList {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(Some(self.pairs.len()))?;
        for (k, v) in &self.pairs {
            m.serialize_entry(k, v)?;
        }
        m.end()
    }
}

impl NvList {
    /// The value named `k`.
    pub fn get(&self, k: &str) -> Option<&Value> {
        self.pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }
    /// An integer value.
    pub fn u64(&self, k: &str) -> Option<u64> {
        match self.get(k)? {
            Value::U64(v) => Some(*v),
            Value::I64(v) => u64::try_from(*v).ok(),
            Value::Bool(b) => Some(u64::from(*b)),
            _ => None,
        }
    }
    /// A string value.
    pub fn str(&self, k: &str) -> Option<&str> {
        match self.get(k)? {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    /// A nested list.
    pub fn list(&self, k: &str) -> Option<&NvList> {
        match self.get(k)? {
            Value::List(l) => Some(l),
            _ => None,
        }
    }
    /// An array of lists (empty when absent).
    pub fn lists(&self, k: &str) -> &[NvList] {
        match self.get(k) {
            Some(Value::Lists(l)) => l,
            _ => &[],
        }
    }
    /// The names of the pairs.
    pub fn names(&self) -> Vec<String> {
        self.pairs.iter().map(|(n, _)| n.clone()).collect()
    }
}

const MAX_DEPTH: u32 = 16;
const MAX_ELEMS: usize = 1 << 20;

struct Xdr<'a> {
    b: &'a [u8],
    p: usize,
}

impl Xdr<'_> {
    fn u32(&mut self) -> Result<u32, String> {
        let s = self.b.get(self.p..self.p + 4).ok_or("nvlist: truncated")?;
        self.p += 4;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u64(&mut self) -> Result<u64, String> {
        let hi = u64::from(self.u32()?);
        let lo = u64::from(self.u32()?);
        Ok(hi << 32 | lo)
    }
    fn opaque(&mut self, n: usize) -> Result<&[u8], String> {
        let padded = n.checked_add(3).ok_or("nvlist: bad length")? & !3;
        let end = self.p.checked_add(padded).ok_or("nvlist: bad length")?;
        let s = self.b.get(self.p..self.p + n).ok_or("nvlist: truncated")?;
        if end > self.b.len() {
            return Err("nvlist: truncated".into());
        }
        self.p = end;
        Ok(s)
    }
    fn string(&mut self) -> Result<String, String> {
        let n = self.u32()? as usize;
        if n > self.b.len() {
            return Err("nvlist: string too long".into());
        }
        Ok(String::from_utf8_lossy(self.opaque(n)?).into_owned())
    }
}

/// Decode a packed nvlist (4-byte header, then the list).
pub fn unpack(buf: &[u8]) -> Result<NvList, String> {
    let h = buf.get(..4).ok_or("nvlist: shorter than its header")?;
    match h[0] {
        1 => {}
        0 => return Err("nvlist: native encoding is not supported (only XDR)".into()),
        e => return Err(format!("nvlist: unknown encoding {e}")),
    }
    let mut x = Xdr { b: buf, p: 4 };
    list(&mut x, 0)
}

fn list(x: &mut Xdr, depth: u32) -> Result<NvList, String> {
    if depth > MAX_DEPTH {
        return Err("nvlist: nested too deeply".into());
    }
    let _version = x.u32()?;
    let _flags = x.u32()?;
    let mut out = NvList::default();
    loop {
        let start = x.p;
        let enc = x.u32()? as usize;
        let dec = x.u32()?;
        if enc == 0 && dec == 0 {
            return Ok(out);
        }
        let end = start.checked_add(enc).ok_or("nvlist: bad pair size")?;
        if enc < 16 || end > x.b.len() {
            return Err(format!("nvlist: bad pair size {enc} at {start}"));
        }
        let name = x.string()?;
        let ty = x.u32()?;
        let n = x.u32()? as usize;
        if n > MAX_ELEMS {
            return Err(format!("nvlist: {name}: {n} elements"));
        }
        let v = value(x, ty, n, end, depth)?;
        // The encoded size spans the pair, nested lists included; never
        // move back over what a nested list consumed.
        x.p = if matches!(v, Value::List(_) | Value::Lists(_)) {
            x.p.max(end)
        } else {
            end
        };
        out.pairs.push((name, v));
    }
}

fn value(x: &mut Xdr, ty: u32, n: usize, end: usize, depth: u32) -> Result<Value, String> {
    // Arrays may carry their own XDR count word before the elements.
    let counted = |x: &mut Xdr, each: usize| -> Result<(), String> {
        let left = end.saturating_sub(x.p);
        if left >= 4 + n * each && n > 0 {
            let save = x.p;
            if x.u32()? as usize != n {
                x.p = save;
            }
        }
        Ok(())
    };
    Ok(match ty {
        1 => Value::Bool(true),
        21 => Value::Bool(x.u32()? != 0),
        2 | 4 | 6 | 23 => Value::U64(u64::from(x.u32()?)),
        3 | 5 | 22 => Value::I64(i64::from(x.u32()? as i32)),
        8 => Value::U64(x.u64()?),
        7 | 18 => Value::I64(x.u64()? as i64),
        9 => Value::Str(x.string()?),
        10 | 26 | 25 => {
            counted(x, 1)?;
            Value::Bytes(x.opaque(n)?.to_vec())
        }
        12 | 14 | 27 | 24 => {
            counted(x, 4)?;
            let mut v = Vec::with_capacity(n.min(4096));
            for _ in 0..n {
                v.push(u64::from(x.u32()?));
            }
            Value::U64s(v)
        }
        16 | 15 => {
            counted(x, 8)?;
            let mut v = Vec::with_capacity(n.min(4096));
            for _ in 0..n {
                v.push(x.u64()?);
            }
            Value::U64s(v)
        }
        17 => {
            let mut v = Vec::with_capacity(n.min(4096));
            for _ in 0..n {
                v.push(x.string()?);
            }
            Value::Strs(v)
        }
        19 => Value::List(list(x, depth + 1)?),
        20 => {
            let mut v = Vec::with_capacity(n.min(256));
            for _ in 0..n {
                v.push(list(x, depth + 1)?);
            }
            Value::Lists(v)
        }
        t => Value::Unknown(t),
    })
}

/// Encode a list as XDR (for tests and fixtures): integers, strings, nested
/// lists and list arrays.
pub fn pack(l: &NvList) -> Vec<u8> {
    let mut out = vec![1, 1, 0, 0];
    pack_list(l, &mut out);
    out
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn pack_list(l: &NvList, out: &mut Vec<u8>) {
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());
    for (k, v) in &l.pairs {
        let start = out.len();
        out.extend_from_slice(&[0; 8]);
        put_str(out, k);
        match v {
            Value::U64(n) => {
                out.extend_from_slice(&8u32.to_be_bytes());
                out.extend_from_slice(&1u32.to_be_bytes());
                out.extend_from_slice(&n.to_be_bytes());
            }
            Value::Str(s) => {
                out.extend_from_slice(&9u32.to_be_bytes());
                out.extend_from_slice(&1u32.to_be_bytes());
                put_str(out, s);
            }
            Value::Bool(_) => {
                out.extend_from_slice(&1u32.to_be_bytes());
                out.extend_from_slice(&0u32.to_be_bytes());
            }
            Value::List(l) => {
                out.extend_from_slice(&19u32.to_be_bytes());
                out.extend_from_slice(&1u32.to_be_bytes());
                pack_list(l, out);
            }
            Value::Lists(ls) => {
                out.extend_from_slice(&20u32.to_be_bytes());
                out.extend_from_slice(&(ls.len() as u32).to_be_bytes());
                for l in ls {
                    pack_list(l, out);
                }
            }
            _ => {
                out.extend_from_slice(&0u32.to_be_bytes());
                out.extend_from_slice(&0u32.to_be_bytes());
            }
        }
        let size = (out.len() - start) as u32;
        out[start..start + 4].copy_from_slice(&size.to_be_bytes());
        out[start + 4..start + 8].copy_from_slice(&size.to_be_bytes());
    }
    out.extend_from_slice(&[0; 8]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> NvList {
        let child = NvList {
            pairs: vec![
                ("type".into(), Value::Str("file".into())),
                ("guid".into(), Value::U64(0xdead_beef_0123_4567)),
            ],
        };
        NvList {
            pairs: vec![
                ("version".into(), Value::U64(5000)),
                ("name".into(), Value::Str("dstest".into())),
                (
                    "vdev_tree".into(),
                    Value::List(NvList {
                        pairs: vec![
                            ("type".into(), Value::Str("mirror".into())),
                            ("children".into(), Value::Lists(vec![child.clone(), child])),
                        ],
                    }),
                ),
                ("feature".into(), Value::Bool(true)),
                ("txg".into(), Value::U64(23)),
            ],
        }
    }

    #[test]
    fn round_trip() {
        let l = sample();
        let b = pack(&l);
        let u = unpack(&b).unwrap();
        assert_eq!(u, l);
        assert_eq!(u.u64("txg"), Some(23));
        assert_eq!(u.list("vdev_tree").unwrap().lists("children").len(), 2);
    }

    #[test]
    fn hostile_input_never_panics() {
        let b = pack(&sample());
        let mut seed = 0x1234_5678u64;
        for i in 0..4000 {
            let mut m = b.clone();
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let pos = (seed >> 33) as usize % m.len();
            m[pos] ^= (seed >> 8) as u8 | 1;
            if i % 3 == 0 {
                m.truncate((seed >> 40) as usize % m.len());
            }
            let _ = unpack(&m);
        }
        assert!(unpack(&[]).is_err());
        assert!(unpack(&[1, 1, 0, 0]).is_err());
    }
}
