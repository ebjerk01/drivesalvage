// SPDX-License-Identifier: GPL-3.0-or-later
//! gzip members from RFC 1952: header flags FEXTRA, FNAME, FCOMMENT, FHCRC;
//! a raw DEFLATE body (RFC 1951); CRC-32 and ISIZE trailer. Only the first
//! member is read (firmware packages do not concatenate gzip members).
//!
//! Provenance: original code from the RFCs.

use super::{crc32, le16, le32, Budget, Member, Opened};

pub(crate) fn open(path: &str, d: &[u8], budget: &mut Budget) -> Opened {
    let mut o = Opened::default();
    let r = (|| -> Result<Member, String> {
        if d.len() < 18 || d[0..3] != [0x1f, 0x8b, 8] {
            return Err("not a gzip stream".into());
        }
        let flg = d[3];
        let mut p = 10usize;
        if flg & 0x04 != 0 {
            p += 2 + usize::from(le16(d, p).ok_or("truncated header")?);
        }
        let mut name = None;
        for bit in [0x08u8, 0x10] {
            if flg & bit != 0 {
                let rest = d.get(p..).ok_or("truncated header")?;
                let n = rest
                    .iter()
                    .take(4096)
                    .position(|&c| c == 0)
                    .ok_or("unterminated header string")?;
                if bit == 0x08 {
                    name = Some(String::from_utf8_lossy(&rest[..n]).into_owned());
                }
                p += n + 1;
            }
        }
        if flg & 0x02 != 0 {
            p += 2;
        }
        let body = d.get(p..d.len() - 8).ok_or("truncated stream")?;
        let isize_ = u64::from(le32(d, d.len() - 4).ok_or("truncated")?);
        let crc = le32(d, d.len() - 8).ok_or("truncated")?;
        // ISIZE is the size modulo 2^32; use the budget as the real bound.
        let limit = budget.max_member.min(budget.left);
        let out = miniz_oxide::inflate::decompress_to_vec_with_limit(
            body,
            usize::try_from(limit).unwrap_or(usize::MAX),
        )
        .map_err(|e| {
            format!(
                "deflate data is damaged or larger than the limit ({:?})",
                e.status
            )
        })?;
        budget.take(out.len() as u64)?;
        if out.len() as u64 & 0xffff_ffff != isize_ {
            o.warnings
                .push("ISIZE does not match the unpacked size".into());
        }
        if crc32(&out) != crc {
            o.warnings
                .push("CRC-32 mismatch (damaged); hashed as found".into());
        }
        let name = name.unwrap_or_else(|| {
            let base = path.rsplit(['!', '/']).next().unwrap_or(path);
            base.strip_suffix(".gz").unwrap_or("unpacked").to_string()
        });
        Ok(Member { name, data: out })
    })();
    match r {
        Ok(m) => o.members.push(m),
        Err(e) => o.warnings.push(e),
    }
    o
}
