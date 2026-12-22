// SPDX-License-Identifier: GPL-3.0-or-later
//! Microsoft Cabinet reading from [MS-CAB] (Microsoft Cabinet Format, public
//! open specification): CFHEADER (2.1), CFFOLDER (2.2), CFFILE (2.3) and
//! CFDATA (2.4) structures. Folders compressed with none, MSZIP ([MS-MCI]:
//! each CFDATA block is "CK" plus a DEFLATE stream whose history carries over
//! between blocks) and LZX ([MS-PATCH] LZXD, through the `lzxd` crate) are
//! read; Quantum is reported and skipped. Multi-cabinet sets are read only as
//! far as this cabinet goes.
//!
//! Provenance: original code from the public specifications.

use miniz_oxide::inflate::core::{decompress, inflate_flags, DecompressorOxide};
use miniz_oxide::inflate::TINFLStatus;

use super::{le16, le32, Budget, Member, Opened};

pub(crate) fn looks_like(d: &[u8]) -> bool {
    d.starts_with(b"MSCF") && le32(d, 4) == Some(0) && d.get(24..26) == Some(&[3, 1])
}

/// The cabinet's length (cbCabinet) when `d` starts with a plausible header.
pub(crate) fn span(d: &[u8]) -> Option<usize> {
    if !looks_like(d) {
        return None;
    }
    let len = usize::try_from(le32(d, 8)?).ok()?;
    let folders = le16(d, 26)?;
    let files = le16(d, 28)?;
    (len >= 36 && len <= d.len() && folders > 0 && files > 0).then_some(len)
}

struct Folder {
    data_off: usize,
    blocks: u16,
    compress: u16,
}

fn cstr(d: &[u8], at: usize) -> Option<(String, usize)> {
    let rest = d.get(at..)?;
    let n = rest.iter().take(1024).position(|&b| b == 0)?;
    Some((String::from_utf8_lossy(&rest[..n]).into_owned(), at + n + 1))
}

/// Unpacks one folder into a buffer of at most `limit` bytes.
fn unpack_folder(
    d: &[u8],
    f: &Folder,
    reserve_data: usize,
    limit: usize,
) -> Result<Vec<u8>, String> {
    // Collect the blocks first: sizes decide the buffer.
    let mut blocks = Vec::new();
    let mut p = f.data_off;
    let mut total = 0usize;
    for _ in 0..f.blocks {
        let cb = usize::from(le16(d, p + 4).ok_or("truncated CFDATA")?);
        let un = usize::from(le16(d, p + 6).ok_or("truncated CFDATA")?);
        let start = p + 8 + reserve_data;
        let data = d.get(start..start + cb).ok_or("CFDATA runs past the end")?;
        total = total.checked_add(un).ok_or("size overflow")?;
        if total > limit {
            return Err(format!("folder unpacks to more than {limit} bytes"));
        }
        blocks.push((data, un));
        p = start + cb;
    }
    let mut out = vec![0u8; total];
    let mut pos = 0usize;
    match f.compress & 0x000f {
        0 => {
            for (data, un) in blocks {
                if data.len() != un {
                    return Err("uncompressed block with differing sizes".into());
                }
                out[pos..pos + un].copy_from_slice(data);
                pos += un;
            }
        }
        1 => {
            let flags = inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
            for (data, un) in blocks {
                let body = data
                    .strip_prefix(b"CK")
                    .ok_or("MSZIP block without its CK signature")?;
                let mut st = DecompressorOxide::new();
                // The block may refer back into earlier blocks' output: pass the
                // whole buffer with `pos` as the start.
                let end = pos + un;
                let (status, _, written) = decompress(&mut st, body, &mut out[..end], pos, flags);
                if status != TINFLStatus::Done || written != un {
                    return Err(format!(
                        "MSZIP block is damaged ({status:?}, {written} of {un} bytes)"
                    ));
                }
                pos = end;
            }
        }
        3 => {
            let bits = (f.compress >> 8) & 0x1f;
            let window = match bits {
                15 => lzxd::WindowSize::KB32,
                16 => lzxd::WindowSize::KB64,
                17 => lzxd::WindowSize::KB128,
                18 => lzxd::WindowSize::KB256,
                19 => lzxd::WindowSize::KB512,
                20 => lzxd::WindowSize::MB1,
                21 => lzxd::WindowSize::MB2,
                _ => {
                    return Err(format!(
                        "LZX window of 2^{bits} bytes is not valid in a CAB"
                    ))
                }
            };
            let mut z = lzxd::Lzxd::new(window);
            for (data, un) in blocks {
                let chunk = z
                    .decompress_next(data, un)
                    .map_err(|e| format!("LZX block is damaged ({e:?})"))?;
                if chunk.len() != un {
                    return Err("LZX block unpacked to the wrong size".into());
                }
                out[pos..pos + un].copy_from_slice(chunk);
                pos += un;
            }
        }
        2 => return Err("Quantum compression is not supported".into()),
        t => return Err(format!("unknown compression type {t}")),
    }
    Ok(out)
}

pub(crate) fn open(d: &[u8], budget: &mut Budget) -> Opened {
    let mut o = Opened::default();
    let parsed = (|| -> Result<(), String> {
        if !looks_like(d) {
            return Err("not a version 1.3 cabinet".into());
        }
        let coff_files =
            usize::try_from(le32(d, 16).ok_or("truncated")?).map_err(|e| e.to_string())?;
        let n_folders = le16(d, 26).ok_or("truncated")?;
        let n_files = le16(d, 28).ok_or("truncated")?;
        let flags = le16(d, 30).ok_or("truncated")?;
        let mut p = 36usize;
        let (mut res_folder, mut res_data) = (0usize, 0usize);
        if flags & 0x0004 != 0 {
            let res_header = usize::from(le16(d, 36).ok_or("truncated")?);
            res_folder = usize::from(*d.get(38).ok_or("truncated")?);
            res_data = usize::from(*d.get(39).ok_or("truncated")?);
            p = 40 + res_header;
        }
        if flags & 0x0001 != 0 {
            o.warnings
                .push("continues a previous cabinet: files that start there are skipped".into());
            p = cstr(d, p).ok_or("truncated")?.1;
            p = cstr(d, p).ok_or("truncated")?.1;
        }
        if flags & 0x0002 != 0 {
            o.warnings
                .push("continues in a next cabinet: files that continue there are skipped".into());
            p = cstr(d, p).ok_or("truncated")?.1;
            p = cstr(d, p).ok_or("truncated")?.1;
        }
        let mut folders = Vec::new();
        for _ in 0..n_folders {
            folders.push(Folder {
                data_off: usize::try_from(le32(d, p).ok_or("truncated CFFOLDER")?)
                    .map_err(|e| e.to_string())?,
                blocks: le16(d, p + 4).ok_or("truncated CFFOLDER")?,
                compress: le16(d, p + 6).ok_or("truncated CFFOLDER")?,
            });
            p += 8 + res_folder;
        }
        let mut files = Vec::new();
        let mut q = coff_files;
        for _ in 0..n_files {
            let size = le32(d, q).ok_or("truncated CFFILE")?;
            let off = le32(d, q + 4).ok_or("truncated CFFILE")?;
            let folder = le16(d, q + 8).ok_or("truncated CFFILE")?;
            let (name, next) = cstr(d, q + 16).ok_or("truncated CFFILE name")?;
            files.push((name, size, off, folder));
            q = next;
        }
        // Unpack each folder once, slice its files out.
        let mut cache: Option<(u16, Vec<u8>)> = None;
        for (name, size, off, folder) in files {
            if folder >= 0xfffd {
                o.warnings.push(format!(
                    "{name}: continued from or into another cabinet; skipped"
                ));
                continue;
            }
            let Some(fd) = folders.get(usize::from(folder)) else {
                o.warnings
                    .push(format!("{name}: folder {folder} does not exist"));
                continue;
            };
            if cache.as_ref().map(|c| c.0) != Some(folder) {
                let limit =
                    usize::try_from(budget.max_member.min(budget.left)).unwrap_or(usize::MAX);
                match unpack_folder(d, fd, res_data, limit) {
                    Ok(v) => cache = Some((folder, v)),
                    Err(e) => {
                        o.warnings.push(format!("folder {folder}: {e}"));
                        cache = Some((folder, Vec::new()));
                    }
                }
            }
            let buf = &cache.as_ref().map(|c| c.1.as_slice()).unwrap_or(&[]);
            let (s, n) = (off as usize, size as usize);
            let Some(bytes) = s.checked_add(n).and_then(|e| buf.get(s..e)) else {
                if !buf.is_empty() {
                    o.warnings
                        .push(format!("{name}: lies outside its folder's data"));
                }
                continue;
            };
            if let Err(e) = budget.take(u64::from(size)) {
                o.warnings.push(format!("{name}: {e}; skipped"));
                continue;
            }
            o.members.push(Member {
                name: name.replace('\\', "/"),
                data: bytes.to_vec(),
            });
        }
        Ok(())
    })();
    if let Err(e) = parsed {
        o.warnings.push(e);
    }
    o
}
