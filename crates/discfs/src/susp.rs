// SPDX-License-Identifier: GPL-3.0-or-later
//! System Use Sharing Protocol entries and the Rock Ridge fields this crate uses.
//!
//! # Provenance
//!
//! Written from IEEE P1281 "System Use Sharing Protocol" draft 1.12 (SUSP) and
//! IEEE P1282 "Rock Ridge Interchange Protocol" draft 1.12 (RRIP), both public:
//! - SUSP 4.1 entry layout (signature, length, version, data);
//! - SUSP 5.1 `CE` continuation area (block, offset, length, each both-byte order);
//! - SUSP 5.3 `SP` indicator (check bytes `BE EF`, `LEN_SKP`), 5.4 `ST`, 5.2 `PD`,
//!   5.5 `ER` extensions reference;
//! - RRIP 4.1.1 `PX` (file mode), 4.1.3 `SL` (symbolic link: the entry's
//!   CONTINUE flag carries the link on into the next `SL` entry, possibly in a
//!   continuation area), 4.1.3.1 component records (flags CONTINUE / CURRENT /
//!   PARENT / ROOT; a component with CONTINUE set goes on in the next component
//!   record, which is how components longer than one record are split), 4.1.4 `NM` (alternate name, flags CONTINUE / CURRENT / PARENT), 4.1.5.1 `CL`,
//!   4.1.5.2 `PL`, 4.1.5.3 `RE` (deep directory relocation), 4.1.6 `TF`
//!   (time stamps, 7-byte or 17-byte form).
//!
//! No Rock Ridge implementation's source was read.

use std::io::{Read, Seek};

use crate::bytes::{both32, slice, u8_at};
use crate::image::DiscImage;
use crate::iso9660::iso_date;

/// Most continuation areas followed for one directory record.
const MAX_CE: usize = 32;

/// What the System Use field of one directory record says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SuInfo {
    /// `SP` found (only meaningful in the root's `.` record), with `LEN_SKP`.
    pub sp: Option<u8>,
    /// `ER` extension identifiers.
    pub er: Vec<String>,
    /// Alternate name (`NM`), concatenated over CONTINUE entries.
    pub nm: Option<String>,
    /// `PX` file mode.
    pub mode: Option<u32>,
    /// `TF` modify time, ISO 8601.
    pub mtime: Option<String>,
    /// `SL` target, only when complete.
    pub symlink: Option<String>,
    /// The record is a symbolic link but its target could not be read whole
    /// (a continuation area is unreadable, or the `SL` entries are truncated or
    /// malformed); `problems` says why. `symlink` is then `None`.
    pub symlink_lost: bool,
    /// `CL` child link: the relocated directory's block.
    pub child_link: Option<u32>,
    /// `RE`: this record is a relocated directory; list it through its `CL`.
    pub relocated: bool,
    /// Any Rock Ridge entry seen.
    pub rock_ridge: bool,
    /// Problems (unreadable continuation areas, malformed entries).
    pub problems: Vec<(Option<u64>, String)>,
}

/// Parse the System Use field `su` of one record. `skip` is the `LEN_SKP` from
/// the root's `SP` entry; `block_size` locates `CE` continuation areas.
pub(crate) fn parse<R: Read + Seek>(
    img: &mut DiscImage<R>,
    su: &[u8],
    skip: u8,
    block_size: u64,
) -> SuInfo {
    let mut info = SuInfo::default();
    let mut nm = String::new();
    let mut nm_seen = false;
    let mut sl = SlState::default();
    // Where the chain of System Use areas was cut short (unreadable or bad
    // continuation area, malformed entry), if it was.
    let mut cut: Option<Option<u64>> = None;
    let mut area: Vec<u8> = su.get(usize::from(skip)..).unwrap_or(&[]).to_vec();
    let mut area_sector: Option<u64> = None;
    let mut hops = 0;
    loop {
        let mut next_ce: Option<(u64, u64, u64)> = None;
        let mut o = 0usize;
        while o + 4 <= area.len() {
            let sig = [area[o], area[o + 1]];
            let len = usize::from(area[o + 2]);
            if len < 4 || o + len > area.len() {
                // SUSP 4.1: an entry is at least 4 bytes. Anything else ends the area
                // (some writers pad with zeros).
                if sig != [0, 0] {
                    info.problems
                        .push((None, "malformed System Use entry; rest ignored".into()));
                    cut = Some(area_sector);
                }
                break;
            }
            let e = &area[o..o + len];
            match &sig {
                b"SP" if len >= 7 && e[4] == 0xBE && e[5] == 0xEF => info.sp = Some(e[6]),
                b"ST" => break,
                b"CE" if len >= 28 => {
                    if let (Some(b), Some(off), Some(l)) =
                        (both32(e, 4), both32(e, 12), both32(e, 20))
                    {
                        next_ce = Some((u64::from(b), u64::from(off), u64::from(l)));
                    }
                }
                b"ER" if len >= 8 => {
                    let id_len = usize::from(e[4]);
                    if let Some(id) = slice(e, 8, id_len) {
                        info.er.push(String::from_utf8_lossy(id).into_owned());
                    }
                }
                b"RR" => info.rock_ridge = true,
                b"PX" if len >= 12 => {
                    info.rock_ridge = true;
                    info.mode = both32(e, 4);
                }
                b"NM" if len >= 5 => {
                    info.rock_ridge = true;
                    let flags = e[4];
                    // CURRENT (bit 1) and PARENT (bit 2) name `.` and `..`.
                    if flags & 0x06 == 0 {
                        nm.push_str(&String::from_utf8_lossy(&e[5..]));
                        nm_seen = true;
                    }
                }
                b"SL" if len >= 5 => {
                    info.rock_ridge = true;
                    sl.entry(e);
                }
                b"CL" if len >= 12 => {
                    info.rock_ridge = true;
                    info.child_link = both32(e, 4);
                }
                b"RE" => {
                    info.rock_ridge = true;
                    info.relocated = true;
                }
                b"TF" if len >= 5 => {
                    info.rock_ridge = true;
                    let flags = e[4];
                    let size = if flags & 0x80 != 0 { 17 } else { 7 };
                    let mut p = 5;
                    for bit in 0..7 {
                        if flags & (1 << bit) == 0 {
                            continue;
                        }
                        if bit == 1 {
                            if let Some(t) = slice(e, p, size) {
                                info.mtime = if size == 7 { iso_date(t) } else { long_date(t) };
                            }
                        }
                        p += size;
                    }
                }
                _ => {}
            }
            o += len;
        }
        let Some((block, off, len)) = next_ce else {
            break;
        };
        hops += 1;
        let ce_sector = Some(block.saturating_mul(block_size) / crate::image::SECTOR);
        if hops > MAX_CE {
            info.problems
                .push((None, "too many continuation areas (loop?)".into()));
            cut = Some(ce_sector);
            break;
        }
        if len > block_size {
            info.problems.push((
                ce_sector,
                format!("continuation area of {len} bytes is larger than a block"),
            ));
            cut = Some(ce_sector);
            break;
        }
        let pos = block.saturating_mul(block_size).saturating_add(off);
        match img.read_meta(pos, len) {
            Ok(b) => {
                area = b;
                area_sector = Some(pos / crate::image::SECTOR);
            }
            Err(e) => {
                info.problems.push((
                    Some(pos / crate::image::SECTOR),
                    format!("Rock Ridge continuation area {e}; names may fall back to ISO 9660"),
                ));
                // A name split over the lost area is incomplete: do not use it.
                if nm_seen {
                    nm_seen = false;
                }
                cut = Some(Some(pos / crate::image::SECTOR));
                break;
            }
        }
    }
    if nm_seen && !nm.is_empty() {
        info.nm = Some(nm);
    }
    let is_link_mode = info.mode.is_some_and(|m| m & 0o170000 == 0o120000);
    match (sl.seen, sl.open(), sl.malformed, cut) {
        // Malformed component records: the target cannot be trusted.
        (true, _, true, _) => {
            info.problems.push((
                area_sector,
                "malformed Rock Ridge symbolic link (SL) component record; link target not \
                 used"
                    .into(),
            ));
            info.symlink_lost = true;
        }
        // The link goes on past where the System Use areas could be read.
        (true, true, false, Some(at)) => {
            info.problems.push((
                at,
                "symbolic link target continues in an unreadable or damaged continuation \
                 area; link target not used"
                    .into(),
            ));
            info.symlink_lost = true;
        }
        // The last SL entry or component says it continues, but nothing follows.
        (true, true, false, None) => {
            info.problems.push((
                area_sector,
                "symbolic link target is incomplete (CONTINUE set on the last SL entry or \
                 component); link target not used"
                    .into(),
            ));
            info.symlink_lost = true;
        }
        (true, false, false, _) => {
            info.symlink = Some(String::from_utf8_lossy(&sl.target).into_owned());
        }
        // A symbolic link (PX) whose SL entries may lie in the lost area.
        (false, _, _, Some(at)) if is_link_mode => {
            info.problems.push((
                at,
                "symbolic link target may lie in an unreadable or damaged continuation area".into(),
            ));
            info.symlink_lost = true;
        }
        (false, ..) => {}
    }
    info
}

/// Rock Ridge `SL` entries of one record, joined over entries and continuation
/// areas (RRIP 4.1.3 / 4.1.3.1).
#[derive(Debug, Default)]
struct SlState {
    /// Raw target bytes: a component split between records may split a UTF-8
    /// sequence, so text is decoded only once the target is whole.
    target: Vec<u8>,
    /// Any `SL` entry seen.
    seen: bool,
    /// The last component record had CONTINUE set: the next record's content
    /// belongs to the same path component.
    component_open: bool,
    /// The last `SL` entry had CONTINUE set: the link goes on in another one.
    entry_open: bool,
    /// A component record ran past the end of its entry.
    malformed: bool,
}

impl SlState {
    /// Component record flags (RRIP 4.1.3.1).
    const CONTINUE: u8 = 0x01;
    const CURRENT: u8 = 0x02;
    const PARENT: u8 = 0x04;
    const ROOT: u8 = 0x08;

    /// One whole `SL` entry `e` (signature, length, version, flags, records).
    fn entry(&mut self, e: &[u8]) {
        self.seen = true;
        let flags = e.get(4).copied().unwrap_or(0);
        let mut c = 5;
        while c < e.len() {
            if c + 2 > e.len() {
                // One stray byte: tolerate zero padding, nothing else.
                self.malformed |= e[c] != 0;
                break;
            }
            let (cflags, clen) = (e[c], e[c + 1]);
            let Some(content) = slice(e, c + 2, usize::from(clen)) else {
                self.malformed = true;
                break;
            };
            let joined = self.component_open;
            self.component_open = cflags & Self::CONTINUE != 0;
            if joined {
                // The rest of the component started in the previous record.
                self.target.extend_from_slice(content);
            } else if cflags & Self::ROOT != 0 {
                self.target.push(b'/');
            } else {
                if !self.target.is_empty() && !self.target.ends_with(b"/") {
                    self.target.push(b'/');
                }
                if cflags & Self::CURRENT != 0 {
                    self.target.push(b'.');
                } else if cflags & Self::PARENT != 0 {
                    self.target.extend_from_slice(b"..");
                } else {
                    self.target.extend_from_slice(content);
                }
            }
            c += 2 + usize::from(clen);
        }
        self.entry_open = flags & Self::CONTINUE != 0;
    }

    /// The target goes on beyond what was seen.
    fn open(&self) -> bool {
        self.entry_open || self.component_open
    }
}

/// ECMA-119 8.4.26.1 17-byte date (`YYYYMMDDHHMMSScc` digits and an offset).
pub(crate) fn long_date(t: &[u8]) -> Option<String> {
    let d = slice(t, 0, 16)?;
    if !d.iter().all(u8::is_ascii_digit) || d.iter().all(|&c| c == b'0') {
        return None;
    }
    let s = std::str::from_utf8(d).ok()?;
    let off = i32::from(u8_at(t, 16)? as i8) * 15;
    Some(format!(
        "{}-{}-{}T{}:{}:{}{}",
        &s[0..4],
        &s[4..6],
        &s[6..8],
        &s[8..10],
        &s[10..12],
        &s[12..14],
        tz(off)
    ))
}

/// `+hh:mm` for an offset in minutes.
pub(crate) fn tz(minutes: i32) -> String {
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", m / 60, m % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{BadRanges, ByteRange};
    use std::io::Cursor;

    fn entry(sig: &[u8; 2], data: &[u8]) -> Vec<u8> {
        let mut v = vec![sig[0], sig[1], (4 + data.len()) as u8, 1];
        v.extend_from_slice(data);
        v
    }

    #[test]
    fn nm_continue_px_sl_and_garbage() {
        let mut img = DiscImage::new(Cursor::new(vec![0u8; 4096]), 0, BadRanges::new()).unwrap();
        let mut su = entry(b"NM", b"\x01long-");
        su.extend(entry(b"NM", b"\x00name.txt"));
        let mut px = Vec::new();
        for v in [0o100644u32, 1, 0, 0] {
            px.extend(v.to_le_bytes());
            px.extend(v.to_be_bytes());
        }
        su.extend(entry(b"PX", &px));
        su.extend(entry(b"SL", b"\x00\x08\x00\x00\x03usr\x00\x03bin"));
        su.extend([0, 0, 0]);
        let i = parse(&mut img, &su, 0, 2048);
        assert_eq!(i.nm.as_deref(), Some("long-name.txt"));
        assert_eq!(i.mode, Some(0o100644));
        assert_eq!(i.symlink.as_deref(), Some("/usr/bin"));
        assert!(i.rock_ridge);
        assert!(i.problems.is_empty());

        // Truncated entry, absurd lengths, a CE pointing out of the image.
        let i = parse(&mut img, &[b'N', b'M', 200, 1, 0], 0, 2048);
        assert_eq!(i.nm, None);
        assert_eq!(i.problems.len(), 1);
        let mut ce = Vec::new();
        for v in [1000u32, 0, 10] {
            ce.extend(v.to_le_bytes());
            ce.extend(v.to_be_bytes());
        }
        let i = parse(&mut img, &entry(b"CE", &ce), 0, 2048);
        assert_eq!(i.problems.len(), 1);
        let i = parse(&mut img, &[0xFF; 300], 200, 2048);
        assert_eq!(
            i,
            SuInfo {
                problems: i.problems.clone(),
                ..Default::default()
            }
        );
    }

    fn ce(block: u32, off: u32, len: u32) -> Vec<u8> {
        let mut d = Vec::new();
        for v in [block, off, len] {
            d.extend(v.to_le_bytes());
            d.extend(v.to_be_bytes());
        }
        entry(b"CE", &d)
    }

    /// A 4-sector image with `area` at the start of sector 1.
    fn img_with(area: &[u8], bad: BadRanges) -> DiscImage<Cursor<Vec<u8>>> {
        let mut v = vec![0u8; 4 * 2048];
        v[2048..2048 + area.len()].copy_from_slice(area);
        DiscImage::new(Cursor::new(v), 0, bad).unwrap()
    }

    /// SL entry: entry flags, then component records `(flags, content)`.
    fn sl(flags: u8, comps: &[(u8, &[u8])]) -> Vec<u8> {
        let mut d = vec![flags];
        for (f, c) in comps {
            d.push(*f);
            d.push(c.len() as u8);
            d.extend_from_slice(c);
        }
        entry(b"SL", &d)
    }

    fn px(mode: u32) -> Vec<u8> {
        let mut d = Vec::new();
        for v in [mode, 1, 0, 0] {
            d.extend(v.to_le_bytes());
            d.extend(v.to_be_bytes());
        }
        entry(b"PX", &d)
    }

    #[test]
    fn sl_component_continue_joins_within_one_entry() {
        // RRIP 4.1.3.1: CONTINUE on a component record means the next record
        // holds more of the same component; no separator between them.
        let mut img = img_with(&[], BadRanges::new());
        let su = sl(
            0,
            &[
                (0x08, b""),
                (0x01, b"ab"),
                (0x01, b"cd"),
                (0x00, b"ef"),
                (0x04, b""),
                (0x00, b"g"),
            ],
        );
        let i = parse(&mut img, &su, 0, 2048);
        assert_eq!(i.symlink.as_deref(), Some("/abcdef/../g"));
        assert!(!i.symlink_lost);
        assert!(i.problems.is_empty(), "{:?}", i.problems);
    }

    #[test]
    fn sl_component_over_250_bytes_split_across_sl_entries() {
        // One 300-byte component: 248 bytes fill the first SL entry (255 bytes
        // long, entry CONTINUE set), the rest is in the next SL entry.
        let long: Vec<u8> = (0..300).map(|k| b'a' + (k % 26) as u8).collect();
        let mut su = sl(0x01, &[(0x01, &long[..248])]);
        assert_eq!(su.len(), 255);
        su.extend(sl(0, &[(0x00, &long[248..]), (0x00, b"end")]));
        let mut img = img_with(&[], BadRanges::new());
        let i = parse(&mut img, &su, 0, 2048);
        let want = format!("{}/end", String::from_utf8(long).unwrap());
        assert_eq!(i.symlink.as_deref(), Some(want.as_str()));
        assert!(i.problems.is_empty(), "{:?}", i.problems);
    }

    #[test]
    fn sl_continued_through_continuation_areas() {
        // The first piece in the record, the rest in a CE area, which itself
        // continues in another CE area; a UTF-8 sequence ("Ω" = CE A9) is split
        // between the records.
        let second_off = 512u32;
        let tail = sl(0, &[(0x02, b""), (0x00, b"last")]);
        let mut area = sl(0x01, &[(0x01, b"dir-\xCE")]);
        area.extend(sl(0x01, &[(0x00, b"\xA9"), (0x00, b"next")]));
        area.extend(ce(1, second_off, tail.len() as u32));
        let mut whole = area.clone();
        whole.resize(second_off as usize, 0);
        whole.extend(&tail);
        let mut img = img_with(&whole, BadRanges::new());
        let mut su = px(0o120777);
        su.extend(ce(1, 0, area.len() as u32));
        let i = parse(&mut img, &su, 0, 2048);
        assert_eq!(i.symlink.as_deref(), Some("dir-Ω/next/./last"));
        assert!(!i.symlink_lost);
        assert!(i.problems.is_empty(), "{:?}", i.problems);

        // The second continuation area is unreadable: reported, no target.
        let mut img = img_with(
            &whole,
            BadRanges::from_ranges([ByteRange::new(2048 + 512, 2048 + 513)]),
        );
        let i = parse(&mut img, &su, 0, 2048);
        assert_eq!(i.symlink, None);
        assert!(i.symlink_lost);
        assert!(
            i.problems
                .iter()
                .any(|(s, m)| *s == Some(1) && m.contains("continues in an unreadable")),
            "{:?}",
            i.problems
        );
    }

    #[test]
    fn sl_in_unreadable_continuation_area_is_reported() {
        let tail = sl(0, &[(0x00, b"target")]);
        let su_first = |head: &[u8]| {
            let mut su = head.to_vec();
            su.extend(ce(1, 0, tail.len() as u32));
            su
        };
        let bad = || BadRanges::from_sectors([(1, 1)]);

        // Split by the entry CONTINUE flag.
        let su = su_first(&sl(0x01, &[(0x00, b"usr")]));
        let i = parse(&mut img_with(&tail, bad()), &su, 0, 2048);
        assert_eq!((i.symlink.as_deref(), i.symlink_lost), (None, true));
        assert_eq!(i.problems.len(), 2, "{:?}", i.problems);
        // Readable: joined.
        let i = parse(&mut img_with(&tail, BadRanges::new()), &su, 0, 2048);
        assert_eq!(i.symlink.as_deref(), Some("usr/target"));

        // Split inside a component.
        let su = su_first(&sl(0x01, &[(0x01, b"tar")]));
        let i = parse(&mut img_with(b"", bad()), &su, 0, 2048);
        assert_eq!((i.symlink.as_deref(), i.symlink_lost), (None, true));

        // No SL before the lost area, but PX says symbolic link.
        let su = su_first(&px(0o120777));
        let i = parse(&mut img_with(&tail, bad()), &su, 0, 2048);
        assert_eq!((i.symlink.as_deref(), i.symlink_lost), (None, true));
        assert!(i.problems.iter().any(|(_, m)| m.contains("may lie in")));
        // ... a regular file is not affected beyond the CE problem.
        let su = su_first(&px(0o100644));
        let i = parse(&mut img_with(&tail, bad()), &su, 0, 2048);
        assert!(!i.symlink_lost);
        assert_eq!(i.problems.len(), 1);

        // A complete link before the lost area is kept (the CE is reported).
        let su = su_first(&sl(0x00, &[(0x00, b"done")]));
        let i = parse(&mut img_with(&tail, bad()), &su, 0, 2048);
        assert_eq!(i.symlink.as_deref(), Some("done"));
        assert_eq!(i.problems.len(), 1);

        // A CE area too large and a CE loop cut the chain the same way.
        let mut su = sl(0x01, &[(0x00, b"a")]);
        su.extend(ce(1, 0, 4096));
        let i = parse(&mut img_with(&tail, BadRanges::new()), &su, 0, 2048);
        assert!(i.symlink_lost);
        let mut looped = sl(0x01, &[(0x01, b"a")]);
        looped.extend(ce(1, 0, looped.len() as u32 + 28));
        let i = parse(&mut img_with(&looped, BadRanges::new()), &looped, 0, 2048);
        assert!(i.symlink_lost);
        assert!(i.problems.iter().any(|(_, m)| m.contains("too many")));
    }

    #[test]
    fn sl_truncated_or_malformed_is_not_used() {
        let mut img = img_with(&[], BadRanges::new());
        // CONTINUE on the last entry, nothing follows.
        let i = parse(&mut img, &sl(0x01, &[(0x00, b"a")]), 0, 2048);
        assert_eq!((i.symlink.as_deref(), i.symlink_lost), (None, true));
        assert!(i.problems[0].1.contains("incomplete"));
        // CONTINUE on the last component, nothing follows.
        let i = parse(&mut img, &sl(0x00, &[(0x01, b"a")]), 0, 2048);
        assert_eq!((i.symlink.as_deref(), i.symlink_lost), (None, true));
        // A component record longer than its entry.
        let i = parse(&mut img, &entry(b"SL", b"\x00\x00\x09abc"), 0, 2048);
        assert_eq!((i.symlink.as_deref(), i.symlink_lost), (None, true));
        assert!(i.problems[0].1.contains("malformed"));
        // A lone trailing byte: zero padding is tolerated, anything else is not.
        let i = parse(&mut img, &entry(b"SL", b"\x00\x00\x01a\x00"), 0, 2048);
        assert_eq!(i.symlink.as_deref(), Some("a"));
        let i = parse(&mut img, &entry(b"SL", b"\x00\x00\x01a\x07"), 0, 2048);
        assert!(i.symlink_lost);
    }

    #[test]
    fn long_dates() {
        assert_eq!(
            long_date(b"2024010203040500\x04").as_deref(),
            Some("2024-01-02T03:04:05+01:00")
        );
        assert_eq!(long_date(b"0000000000000000\x00"), None);
        assert_eq!(long_date(b"20240102"), None);
    }
}
