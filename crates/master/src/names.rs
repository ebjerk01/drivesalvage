// SPDX-License-Identifier: GPL-3.0-or-later
//! File identifiers for each file system, unique within each directory.
//!
//! # Provenance
//!
//! - ECMA-119 7.4.1 (d-characters `A-Z 0-9 _`), 7.4.2 (a-characters), 7.5 (file
//!   identifier: name, `.`, extension, `;`, version; at least one of name and
//!   extension non-empty), 7.6 (directory identifiers), 10.1 / 10.2 / 10.3
//!   (interchange level 1: names of at most 8 and extensions of at most 3
//!   d-characters, directory identifiers of at most 8; levels 2 and 3: name plus
//!   extension at most 30, directory identifiers at most 31).
//! - Joliet specification (Microsoft, 1995): identifiers in UCS-2 big-endian, at
//!   most 64 characters, and the characters `*`, `/`, `:`, `;`, `?`, `\` and
//!   those below U+0020 are not allowed.
//! - OSTA UDF 2.60 2.1.1 / ECMA-167 1/7.2.12: CS0 compressed Unicode (compression
//!   ID 8 for characters up to U+00FF, 16 for UCS-2 big-endian); a File Identifier
//!   is at most 255 bytes (4/14.4.4) including the compression ID.
//!
//! Shortened or clashing names get a numeric suffix (`NAME1.TXT`, `name~1.txt`).
//! Original code.

use std::collections::HashSet;

/// ECMA-119 d-characters: upper-case A-Z, digits, underscore.
pub(crate) fn d_chars(s: &str) -> String {
    s.chars()
        .map(|c| {
            let u = c.to_ascii_uppercase();
            if u.is_ascii_uppercase() || u.is_ascii_digit() || u == '_' {
                u
            } else {
                '_'
            }
        })
        .collect()
}

/// ECMA-119 a-characters (d-characters plus space and `!"%&'()*+,-./:;<=>?`).
pub(crate) fn a_chars(s: &str) -> String {
    s.chars()
        .map(|c| {
            let u = c.to_ascii_uppercase();
            if u.is_ascii_uppercase() || u.is_ascii_digit() || " _!\"%&'()*+,-./:;<=>?".contains(u)
            {
                u
            } else {
                '_'
            }
        })
        .collect()
}

/// `(base, extension)`: split at the last `.` that is not the first character.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

fn take(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Primary ISO 9660 identifiers for one directory.
pub(crate) struct IsoNamer {
    level: u8,
    used: HashSet<String>,
}

impl IsoNamer {
    pub fn new(level: u8) -> IsoNamer {
        IsoNamer {
            level,
            used: HashSet::new(),
        }
    }

    /// Reserve a directory identifier (`RR_MOVED`).
    pub fn reserve(&mut self, ident: &str) {
        self.used.insert(ident.to_string());
    }

    fn unique(&mut self, base: &str, max_base: usize, ext: Option<&str>) -> (String, bool) {
        let key = |b: &str| match ext {
            Some(e) => format!("{b}.{e}"),
            None => b.to_string(),
        };
        if self.used.insert(key(base)) {
            return (key(base), false);
        }
        for n in 1u64.. {
            let s = n.to_string();
            let keep = max_base.saturating_sub(s.len());
            let b = format!("{}{s}", take(base, keep));
            if self.used.insert(key(&b)) {
                return (key(&b), true);
            }
        }
        unreachable!("the counter is unbounded")
    }

    /// A file identifier, `NAME.EXT;1`; the flag says it was shortened or made
    /// unique (beyond the character mapping).
    pub fn file(&mut self, name: &str) -> (Vec<u8>, bool) {
        let (b, e) = split_ext(name);
        let (b, e) = (d_chars(b), d_chars(e));
        let (max_b, max_e) = if self.level == 1 {
            (8, 3)
        } else {
            let e_len = e.len().min(29);
            (30 - e_len, e_len)
        };
        let mut base = take(&b, max_b);
        let ext = take(&e, max_e);
        let mut cut = base.len() < b.len() || ext.len() < e.len();
        if base.is_empty() && ext.is_empty() {
            base = "_".into();
            cut = true;
        }
        let (ident, again) = self.unique(&base, max_b, Some(&ext));
        let mut v = ident.into_bytes();
        v.extend_from_slice(b";1");
        (v, cut || again)
    }

    /// A directory identifier.
    pub fn dir(&mut self, name: &str) -> (Vec<u8>, bool) {
        let max = if self.level == 1 { 8 } else { 31 };
        let d = d_chars(name);
        let mut base = take(&d, max);
        let mut cut = base.len() < d.len();
        if base.is_empty() {
            base = "_".into();
            cut = true;
        }
        let (ident, again) = self.unique(&base, max, None);
        (ident.into_bytes(), cut || again)
    }
}

/// Largest Joliet identifier, in UCS-2 code units (without `;1`).
pub(crate) const JOLIET_MAX: usize = 64;

fn joliet_char(c: char) -> char {
    if (c as u32) < 0x20 || "*/:;?\\".contains(c) {
        '_'
    } else {
        c
    }
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// The longest prefix of `s` that fits in `units` UTF-16 code units.
fn take16(s: &str, units: usize) -> String {
    let mut n = 0;
    s.chars()
        .take_while(|c| {
            n += c.len_utf16();
            n <= units
        })
        .collect()
}

/// Joliet identifiers for one directory.
pub(crate) struct JolietNamer {
    used: HashSet<String>,
}

impl JolietNamer {
    pub fn new() -> JolietNamer {
        JolietNamer {
            used: HashSet::new(),
        }
    }

    /// The identifier in UCS-2 big-endian (`;1` added for files); the flag says
    /// it was shortened or made unique.
    pub fn name(&mut self, name: &str, file: bool) -> (Vec<u8>, bool) {
        let mapped: String = name.chars().map(joliet_char).collect();
        let (b, e) = if file {
            split_ext(&mapped)
        } else {
            (mapped.as_str(), "")
        };
        let join = |b: &str| {
            if e.is_empty() && !(file && mapped.ends_with('.')) {
                b.to_string()
            } else {
                format!("{b}.{e}")
            }
        };
        let e_units = utf16_len(e);
        // Keep the extension when it is short; otherwise cut the whole name.
        let (max_b, keep_ext) = if e_units > 0 && e_units + 2 <= JOLIET_MAX / 2 {
            (JOLIET_MAX - e_units - 1, true)
        } else {
            (JOLIET_MAX, false)
        };
        let mut cut = false;
        let mut candidate = mapped.clone();
        if utf16_len(&mapped) > JOLIET_MAX {
            cut = true;
            candidate = if keep_ext {
                join(&take16(b, max_b))
            } else {
                take16(&mapped, JOLIET_MAX)
            };
        }
        let mut again = false;
        if !self.used.insert(candidate.clone()) {
            again = true;
            for n in 1u64.. {
                let s = format!("~{n}");
                let c = if keep_ext {
                    format!("{}{s}.{e}", take16(b, max_b - s.len()))
                } else {
                    let mut t = take16(&candidate, JOLIET_MAX - s.len());
                    t.push_str(&s);
                    t
                };
                if self.used.insert(c.clone()) {
                    candidate = c;
                    break;
                }
            }
        }
        let mut units: Vec<u16> = candidate.encode_utf16().collect();
        if file {
            units.extend(";1".encode_utf16());
        }
        (
            units.iter().flat_map(|u| u.to_be_bytes()).collect(),
            cut || again,
        )
    }
}

/// OSTA CS0 bytes of `s`: compression ID 8 when every character is at most
/// U+00FF, else 16 (UTF-16 big-endian). At most `max` bytes including the ID;
/// the flag says the string was cut.
pub(crate) fn cs0(s: &str, max: usize) -> (Vec<u8>, bool) {
    if max == 0 {
        return (Vec::new(), !s.is_empty());
    }
    if s.chars().all(|c| (c as u32) <= 0xFF) {
        let n = s.chars().count();
        let mut v = vec![8u8];
        v.extend(s.chars().take(max - 1).map(|c| c as u32 as u8));
        (v, n > max - 1)
    } else {
        let units = (max - 1) / 2;
        let t = take16(s, units);
        let mut v = vec![16u8];
        v.extend(t.encode_utf16().flat_map(u16::to_be_bytes));
        (v, t.len() < s.len())
    }
}

/// UDF file identifiers for one directory.
pub(crate) struct UdfNamer {
    used: HashSet<Vec<u8>>,
}

impl UdfNamer {
    pub fn new() -> UdfNamer {
        UdfNamer {
            used: HashSet::new(),
        }
    }

    /// CS0 bytes of the identifier (at most 255); the flag says it was shortened
    /// or made unique.
    pub fn name(&mut self, name: &str) -> (Vec<u8>, bool) {
        let (v, cut) = cs0(name, 255);
        if !cut && self.used.insert(v.clone()) {
            return (v, false);
        }
        let (b, e) = split_ext(name);
        for n in 1u64.. {
            let s = if cut && n == 1 {
                String::new()
            } else {
                format!("~{n}")
            };
            // Cut the base until base + suffix + extension fits.
            let mut keep = b.chars().count();
            loop {
                let cand = if e.is_empty() {
                    format!("{}{s}", take(b, keep))
                } else {
                    format!("{}{s}.{e}", take(b, keep))
                };
                let (v, c) = cs0(&cand, 255);
                if !c {
                    if self.used.insert(v.clone()) {
                        return (v, true);
                    }
                    break;
                }
                if keep == 0 {
                    // The extension alone is too long: cut the whole name.
                    let mut all = name.chars().count();
                    loop {
                        let (v, c) = cs0(&format!("{}{s}", take(name, all)), 255);
                        if !c || all == 0 {
                            if self.used.insert(v.clone()) {
                                return (v, true);
                            }
                            break;
                        }
                        all -= 1;
                    }
                    break;
                }
                keep -= 1;
            }
        }
        unreachable!("the counter is unbounded")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[u8]) -> String {
        String::from_utf8(v.to_vec()).unwrap()
    }

    fn j(v: &[u8]) -> String {
        char::decode_utf16(v.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])))
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn iso_levels() {
        let mut n = IsoNamer::new(1);
        assert_eq!(s(&n.file("readme.txt").0), "README.TXT;1");
        assert!(n.file("readme.txt").1);
        assert_eq!(s(&n.file("Long File Name.html").0), "LONG_FIL.HTM;1");
        assert_eq!(s(&n.file("Long File Name.htmx").0), "LONG_FI1.HTM;1");
        assert_eq!(s(&n.file("noext").0), "NOEXT.;1");
        assert_eq!(s(&n.file(".hidden").0), "_HIDDEN.;1");
        assert_eq!(s(&n.dir("my.dir").0), "MY_DIR");
        assert_eq!(s(&n.dir("Ärger").0), "_RGER");
        let mut n = IsoNamer::new(2);
        let (v, cut) = n.file("a-very-long-file-name-that-goes-on-and-on.tar.gz");
        assert_eq!(s(&v), "A_VERY_LONG_FILE_NAME_THAT_G.GZ;1");
        assert!(cut);
        assert_eq!(s(&n.dir("x").0), "X");
        assert_eq!(s(&n.dir("X").0), "X1");
        n.reserve("RR_MOVED");
        assert_eq!(s(&n.dir("rr_moved").0), "RR_MOVED1");
    }

    #[test]
    fn joliet_names() {
        let mut n = JolietNamer::new();
        assert_eq!(j(&n.name("Ünïcode name.txt", true).0), "Ünïcode name.txt;1");
        assert_eq!(j(&n.name("a:b?c", false).0), "a_b_c");
        let long = "x".repeat(80) + ".txt";
        let (v, cut) = n.name(&long, true);
        assert!(cut);
        assert_eq!(j(&v), "x".repeat(60) + ".txt;1");
        let (v, _) = n.name(&("x".repeat(81) + ".txt"), true);
        assert_eq!(j(&v), "x".repeat(58) + "~1.txt;1");
        let (v, _) = n.name(&"y".repeat(100), false);
        assert_eq!(j(&v).chars().count(), 64);
        assert_eq!(j(&n.name("emoji 😀", false).0), "emoji 😀");
    }

    #[test]
    fn cs0_and_udf_names() {
        assert_eq!(cs0("café", 255).0, b"\x08caf\xe9");
        assert_eq!(cs0("Ω", 255).0, vec![16, 0x03, 0xA9]);
        assert_eq!(cs0("abcdef", 4), (b"\x08abc".to_vec(), true));
        let mut n = UdfNamer::new();
        assert_eq!(n.name("a.txt"), (b"\x08a.txt".to_vec(), false));
        let long = "é".repeat(300) + ".txt";
        let (v, cut) = n.name(&long);
        assert!(cut && v.len() <= 255 && v.ends_with(b".txt"));
        let (v2, _) = n.name(&("é".repeat(301) + ".txt"));
        assert!(v2 != v && v2.len() <= 255 && v2.ends_with(b"~2.txt"));
        let wide = "Ω".repeat(200);
        let (v, cut) = n.name(&wide);
        assert!(cut && v.len() <= 255 && v[0] == 16);
    }
}
