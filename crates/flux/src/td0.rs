// SPDX-License-Identifier: GPL-3.0-or-later
//! Teledisk `.td0` sector images, plain and with "advanced" compression.
//!
//! A 12-byte header: signature `TD` (plain) or `td` (everything after the
//! header is LZHUF-compressed, see [`crate::lzhuf`]), volume sequence,
//! check signature, version (0x15 = 2.1), data rate (0 250, 1 300, 2 500
//! kbit/s; bit 7 FM), drive type, stepping (bit 7: a comment block
//! follows), DOS allocation flag, sides and a CRC-16 of the first ten
//! bytes (polynomial 0xA097, preset 0, stored low byte first). Optional
//! comment block: CRC, length, date and time (6 bytes), text. Then tracks:
//! sector count (0xFF ends the image), cylinder, head (bit 7: FM) and a
//! check byte; per sector a 6-byte header (cylinder, head, sector, size
//! code, flags, check byte; flags 0x02 CRC error, 0x04 deleted data,
//! 0x10 data not stored because DOS did not allocate the sector, 0x20 no
//! data field, 0x40 no ID field) and, when data is stored, a block: its
//! 16-bit length, the method (0 raw; 1 a 16-bit repeat count and a 2-byte
//! pattern; 2 runs: a 0 byte then a count and that many literal bytes, or a
//! code n then a repeat count and a pattern of 2^n bytes).
//!
//! Version 1.x images with the older LZW compression are not supported.
//!
//! Provenance: the public Teledisk format notes (Dave Dunfield's TD0
//! notes and Will Kranz's Teledisk format description), and Okumura's
//! LZHUF description for the advanced compression. The method-2 pattern
//! length is read as 2^n bytes; images seen in practice use n = 1 (two
//! bytes), where every description agrees. Original code.

use crate::crc::crc16_poly;
use crate::error::bad;
use crate::lzhuf;
use crate::secimg::{SecRecord, SecTrack, SectorImage};
use crate::track::Encoding;
use crate::vote::SectorStatus;
use crate::Error;

pub const MAX_FILE: u64 = 64 << 20;
/// Most bytes a compressed image may expand to.
pub const MAX_EXPANDED: usize = 64 << 20;

/// The header CRC (polynomial 0xA097, preset 0).
pub fn header_crc(h: &[u8]) -> u16 {
    crc16_poly(0xA097, 0, h)
}

/// Does this look like a Teledisk file?
pub fn sniff(d: &[u8]) -> bool {
    d.len() >= 12
        && (&d[..2] == b"TD" || &d[..2] == b"td")
        && header_crc(&d[..10]) == u16::from_le_bytes([d[10], d[11]])
}

fn expand_block(method: u8, b: &[u8], size: usize) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(size);
    match method {
        0 => out.extend_from_slice(&b[..b.len().min(size)]),
        1 => {
            if b.len() < 4 {
                return Err(bad("TD0: short repeat block"));
            }
            let n = usize::from(u16::from_le_bytes([b[0], b[1]]));
            for _ in 0..n.min(size / 2 + 1) {
                out.extend_from_slice(&b[2..4]);
            }
        }
        2 => {
            let mut p = 0;
            while out.len() < size && p < b.len() {
                let code = b[p];
                if code == 0 {
                    let n = usize::from(*b.get(p + 1).ok_or_else(|| bad("TD0: short run"))?);
                    let lit = b
                        .get(p + 2..p + 2 + n)
                        .ok_or_else(|| bad("TD0: short literal run"))?;
                    out.extend_from_slice(lit);
                    p += 2 + n;
                } else {
                    if code > 7 {
                        return Err(bad(format!("TD0: run code {code}")));
                    }
                    let len = 1usize << code;
                    let n = usize::from(*b.get(p + 1).ok_or_else(|| bad("TD0: short run"))?);
                    let pat = b
                        .get(p + 2..p + 2 + len)
                        .ok_or_else(|| bad("TD0: short pattern"))?;
                    for _ in 0..n {
                        if out.len() >= size {
                            break;
                        }
                        out.extend_from_slice(pat);
                    }
                    p += 2 + len;
                }
            }
        }
        m => return Err(bad(format!("TD0: unknown data method {m}"))),
    }
    out.truncate(size);
    Ok(out)
}

/// Parse a TD0 file.
pub fn parse(d: &[u8]) -> Result<SectorImage, Error> {
    if d.len() < 12 || (&d[..2] != b"TD" && &d[..2] != b"td") {
        return Err(bad("not a Teledisk file (no TD/td signature)"));
    }
    let h = &d[..12];
    let mut img = SectorImage {
        format_name: "Teledisk (.td0)",
        ..Default::default()
    };
    if header_crc(&h[..10]) != u16::from_le_bytes([h[10], h[11]]) {
        img.warnings.push("TD0 header CRC mismatch".into());
    }
    let advanced = &h[..2] == b"td";
    let version = h[4];
    let rate = match h[5] & 3 {
        0 => 250.0,
        1 => 300.0,
        _ => 500.0,
    };
    let fm_disk = h[5] & 0x80 != 0;
    img.details.push((
        "version".into(),
        format!("{}.{}", version / 10, version % 10),
    ));
    img.details.push((
        "compression".into(),
        if advanced { "advanced (LZHUF)" } else { "none" }.into(),
    ));
    img.details.push(("sides".into(), h[9].to_string()));
    if advanced && version < 20 {
        return Err(bad(format!(
            "Teledisk {}.{} compressed images use the older LZW method, which is not supported",
            version / 10,
            version % 10
        )));
    }
    let body: std::borrow::Cow<[u8]> = if advanced {
        std::borrow::Cow::Owned(lzhuf::decompress(&d[12..], MAX_EXPANDED))
    } else {
        std::borrow::Cow::Borrowed(&d[12..])
    };
    let b = &body[..];
    let mut p = 0usize;
    let take = |p: &mut usize, n: usize| -> Result<&[u8], Error> {
        let s = b
            .get(*p..*p + n)
            .ok_or_else(|| bad(format!("TD0: truncated at byte {} of the data", *p + 12)))?;
        *p += n;
        Ok(s)
    };
    if h[7] & 0x80 != 0 {
        let c = take(&mut p, 10)?;
        let len = usize::from(u16::from_le_bytes([c[2], c[3]]));
        let (y, mo, da, hh, mi, ss) = (c[4], c[5], c[6], c[7], c[8], c[9]);
        let text = take(&mut p, len)?;
        let text: String = String::from_utf8_lossy(text)
            .split('\0')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        img.details.push((
            "date".into(),
            format!(
                "{:04}-{:02}-{:02} {hh:02}:{mi:02}:{ss:02}",
                1900 + u32::from(y),
                mo + 1,
                da
            ),
        ));
        if !text.trim().is_empty() {
            img.details
                .push(("comment".into(), text.chars().take(400).collect()));
        }
    }
    loop {
        if img.tracks.len() >= 1024 {
            return Err(bad("TD0: more than 1024 tracks"));
        }
        let Ok(th) = take(&mut p, 1) else {
            img.warnings
                .push("TD0: no end-of-image marker (truncated file)".into());
            break;
        };
        let nsec = th[0];
        if nsec == 0xFF {
            break;
        }
        let Ok(th) = take(&mut p, 3) else {
            img.warnings.push("TD0: truncated track header".into());
            break;
        };
        let (cyl, head) = (th[0], th[1]);
        let fm = fm_disk || head & 0x80 != 0;
        let mut t = SecTrack {
            cyl,
            head: head & 1,
            encoding: if fm {
                Encoding::IbmFm
            } else {
                Encoding::IbmMfm
            },
            rate_kbps: Some(rate),
            sectors: Vec::new(),
        };
        let mut truncated = false;
        for _ in 0..nsec {
            let Ok(sh) = take(&mut p, 6) else {
                truncated = true;
                break;
            };
            let (sc, shd, sn, code, flags) = (sh[0], sh[1], sh[2], sh[3], sh[4]);
            let mut rec = SecRecord {
                cyl: sc,
                head: shd,
                sector: sn,
                size_code: code.min(7),
                status: SectorStatus::Good,
                deleted: flags & 0x04 != 0,
                data: Vec::new(),
            };
            if flags & 0x30 == 0 && code <= 6 {
                let Ok(l) = take(&mut p, 2) else {
                    truncated = true;
                    break;
                };
                let len = usize::from(u16::from_le_bytes([l[0], l[1]]));
                let Ok(blk) = take(&mut p, len) else {
                    truncated = true;
                    break;
                };
                if blk.is_empty() {
                    return Err(bad("TD0: empty data block"));
                }
                rec.data = expand_block(blk[0], &blk[1..], 128usize << code)?;
                if flags & 0x02 != 0 {
                    rec.status = SectorStatus::Bad;
                }
            } else {
                rec.status = SectorStatus::NoData;
            }
            if flags & 0x01 != 0 && t.sectors.iter().any(|s| s.sector == sn) {
                continue;
            }
            t.sectors.push(rec);
        }
        img.tracks.push(t);
        if truncated {
            img.warnings
                .push(format!("TD0: truncated in cylinder {cyl}"));
            break;
        }
    }
    Ok(img)
}
