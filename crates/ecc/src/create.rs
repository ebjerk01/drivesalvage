// SPDX-License-Identifier: GPL-3.0-or-later
//! Creating ECC data: a sidecar file, or an augmented image (the image followed
//! by its ECC area, sized to fill a medium).
//!
//! The encoder reads the image in batches of rows: for rows `[r0, r1)` it reads
//! one contiguous run of blocks from every data layer, so the I/O stays
//! sequential per layer. A reader thread fetches the next batch while worker
//! threads encode the current one (each worker takes a share of the rows; per
//! row it accumulates `k * m` block multiply-adds into `m` parity blocks).
//!
//! Provenance: original code; format in `docs/ECC-FORMAT.md`.

use std::fs::File;
use std::path::Path;
use std::sync::mpsc::sync_channel;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::crc::crc32c;
use crate::format::{encode_table_block, Header, Kind, Layout, Params};
use crate::io::{
    file_digest, open_input, read_full_at, sha256, write_full_at, Control, Counter, NewFile,
};
use crate::rs::Code;
use crate::Error;

/// Bytes of data held per batch (all layers), a bound on memory use.
const BATCH_BYTES: usize = 48 << 20;

/// Named redundancy levels (parity layers / roots).
pub const ROOTS_LOW: u16 = 16;
/// The default: 32 roots, 14.3 % (as dvdisaster's "normal").
pub const ROOTS_NORMAL: u16 = 32;
/// 64 roots, 33.5 %.
pub const ROOTS_HIGH: u16 = 64;

/// Parse a redundancy: `low`, `normal`, `high`, `N%` (of the data) or `Nr` /
/// `N` roots.
pub fn parse_redundancy(s: &str) -> Result<u16, String> {
    match s {
        "low" => return Ok(ROOTS_LOW),
        "normal" => return Ok(ROOTS_NORMAL),
        "high" => return Ok(ROOTS_HIGH),
        _ => {}
    }
    if let Some(p) = s.strip_suffix('%') {
        let p: f64 = p
            .trim()
            .parse()
            .map_err(|_| format!("redundancy '{s}': not a percentage"))?;
        if !(0.5..=2000.0).contains(&p) {
            return Err(format!("redundancy '{s}': must be 0.5% to 2000%"));
        }
        // m / (255 - m) = p / 100.
        let m = (255.0 * p / (100.0 + p)).round().clamp(1.0, 254.0);
        return Ok(m as u16);
    }
    let n = s.strip_suffix('r').unwrap_or(s);
    let n: u16 = n
        .parse()
        .map_err(|_| format!("redundancy '{s}': expected low, normal, high, N% or N roots"))?;
    if !(1..=254).contains(&n) {
        return Err(format!("redundancy '{s}': 1 to 254 roots"));
    }
    Ok(n)
}

/// What to create.
#[derive(Debug, Clone)]
pub struct CreateOptions {
    /// Parity layers (roots).
    pub roots: u16,
    /// Block size in bytes.
    pub block_size: u32,
    /// Creator string stored in the header.
    pub creator: String,
    /// Replace an existing output.
    pub overwrite: bool,
}

impl Default for CreateOptions {
    fn default() -> Self {
        CreateOptions {
            roots: ROOTS_NORMAL,
            block_size: 2048,
            creator: format!("drivesalvage {}", env!("CARGO_PKG_VERSION")),
            overwrite: false,
        }
    }
}

/// What a create or augment produced.
#[derive(Debug, Clone, Serialize)]
pub struct CreateReport {
    /// Sidecar or augmented.
    pub kind: Kind,
    /// The output file.
    pub output: String,
    /// Code and layout.
    pub params: Params,
    /// ECC area layout (blocks).
    pub layout: Layout,
    /// Redundancy in percent of the data.
    pub redundancy_percent: f64,
    /// Bytes of ECC data (the sidecar size, or what augmenting added).
    pub ecc_bytes: u64,
    /// Output size in bytes.
    pub output_bytes: u64,
    /// Image digest (hex), see the format description.
    pub digest: String,
    /// Augmented: blocks of the medium the image was sized for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_blocks: Option<u64>,
    /// Wall-clock seconds.
    pub seconds: f64,
    /// Seconds spent encoding (after the digest/copy pass).
    pub encode_seconds: f64,
    /// Image megabytes (10^6 bytes) per second, encode phase.
    pub encode_mb_per_s: f64,
    /// Image megabytes per second, whole run.
    pub mb_per_s: f64,
    /// Worker threads.
    pub threads: usize,
    /// Multiply-accumulate kernel used.
    pub kernel: &'static str,
}

/// Where the data and the ECC area are.
pub(crate) struct Target<'a> {
    pub img: &'a File,
    /// File offset of data block 0.
    pub img_off: u64,
    pub area: &'a File,
    /// File offset of the area's block 0.
    pub area_off: u64,
}

struct Batch {
    r0: u64,
    rows: usize,
    /// Layer-major: layer j, row r at `(j * rows + (r - r0)) * b`.
    data: Vec<u8>,
}

/// Encode all rows: write the parity blocks into the area and return the
/// checksums of the data blocks and of the parity blocks.
pub(crate) fn encode(p: &Params, t: &Target, ctl: &Control) -> Result<(Vec<u32>, Vec<u32>), Error> {
    let code = Code::new(usize::from(p.data_layers), usize::from(p.parity_layers))
        .ok_or_else(|| Error::Invalid("bad code parameters".into()))?;
    let (k, m, b) = (code.k(), code.m(), p.b());
    let l = p.layer_blocks;
    let rows_per_batch = (BATCH_BYTES / (k * b)).clamp(1, l.min(1 << 20) as usize);
    let layout = p.layout();
    let mut data_crc = vec![0u32; p.data_blocks as usize];
    let mut parity_crc = vec![0u32; p.parity_blocks() as usize];
    let workers = ctl.workers();
    let counter = Counter::new(*ctl, "encode", "bytes", p.data_bytes);
    let (tx, rx) = sync_channel::<Result<Batch, Error>>(1);
    std::thread::scope(|s| -> Result<(), Error> {
        // Reader.
        s.spawn(move || {
            let mut r0 = 0u64;
            while r0 < l {
                if ctl.check().is_err() {
                    return;
                }
                let rows = (rows_per_batch as u64).min(l - r0) as usize;
                let mut data = vec![0u8; k * rows * b];
                let mut res = Ok(());
                for j in 0..k {
                    let first = j as u64 * l + r0;
                    if first >= p.data_blocks {
                        break;
                    }
                    let n = (rows as u64).min(p.data_blocks - first) as usize;
                    let off = j * rows * b;
                    let want = ((first + n as u64) * b as u64).min(p.data_bytes) - first * b as u64;
                    match read_full_at(
                        t.img,
                        &mut data[off..off + want as usize],
                        t.img_off + first * b as u64,
                    ) {
                        Ok(got) if got as u64 == want => {}
                        Ok(_) => {
                            res = Err(Error::Io(
                                "the image is shorter than when the run started".into(),
                            ));
                            break;
                        }
                        Err(e) => {
                            res = Err(Error::Io(format!("cannot read the image: {e}")));
                            break;
                        }
                    }
                }
                let failed = res.is_err();
                if tx.send(res.map(|()| Batch { r0, rows, data })).is_err() || failed {
                    return;
                }
                r0 += rows as u64;
            }
        });
        let mut gathered = vec![0u8; m * rows_per_batch * b];
        for batch in rx {
            let batch = batch?;
            ctl.check()?;
            let rows = batch.rows;
            // Row-major parity: row i's m blocks at (i * m + p) * b.
            let mut parity = vec![0u8; rows * m * b];
            let per = rows.div_ceil(workers);
            let crcs: Vec<Vec<(u64, u32)>> = std::thread::scope(|s2| {
                let hs: Vec<_> = parity
                    .chunks_mut(per * m * b)
                    .enumerate()
                    .map(|(w, par)| {
                        let code = &code;
                        let data = &batch.data;
                        s2.spawn(move || {
                            let mut out = Vec::new();
                            for (i, prow) in par.chunks_exact_mut(m * b).enumerate() {
                                let ri = w * per + i;
                                let row = batch.r0 + ri as u64;
                                for j in 0..k {
                                    if p.data_block(row, j).is_none() {
                                        continue;
                                    }
                                    let off = (j * rows + ri) * b;
                                    let blk = &data[off..off + b];
                                    code.encode_add(j, blk, prow);
                                    out.push((j as u64 * l + row, crc32c(blk)));
                                }
                                for (q, pb) in prow.chunks_exact(b).enumerate() {
                                    out.push((u64::MAX - (q as u64 * l + row), crc32c(pb)));
                                }
                            }
                            out
                        })
                    })
                    .collect();
                hs.into_iter()
                    .map(|h| h.join().unwrap_or_default())
                    .collect()
            });
            for (idx, c) in crcs.into_iter().flatten() {
                if idx < p.data_blocks {
                    data_crc[idx as usize] = c;
                } else {
                    parity_crc[(u64::MAX - idx) as usize] = c;
                }
            }
            // Gather parity layer by layer and write each run in one call.
            let g = &mut gathered[..m * rows * b];
            for q in 0..m {
                for i in 0..rows {
                    let src = (i * m + q) * b;
                    let dst = (q * rows + i) * b;
                    g[dst..dst + b].copy_from_slice(&parity[src..src + b]);
                }
                let blk = layout.parity + q as u64 * l + batch.r0;
                write_full_at(
                    t.area,
                    &g[q * rows * b..(q + 1) * rows * b],
                    t.area_off + blk * b as u64,
                )
                .map_err(|e| Error::Io(format!("cannot write the ECC data: {e}")))?;
            }
            let bytes: u64 = (0..k)
                .filter_map(|j| {
                    let first = j as u64 * l + batch.r0;
                    (first < p.data_blocks).then(|| (rows as u64).min(p.data_blocks - first))
                })
                .sum::<u64>()
                * b as u64;
            counter.add(bytes);
        }
        Ok(())
    })?;
    ctl.check()?;
    counter.finish();
    Ok((data_crc, parity_crc))
}

/// Write both checksum table copies and both headers into the area.
pub(crate) fn write_metadata(
    h: &Header,
    entries: &[u32],
    area: &File,
    area_off: u64,
) -> Result<(), Error> {
    let p = &h.params;
    let lay = p.layout();
    let b = p.b() as u64;
    let per = p.entries_per_table_block() as usize;
    let wr = |blk: u64, bytes: &[u8]| {
        write_full_at(area, bytes, area_off + blk * b)
            .map_err(|e| Error::Io(format!("cannot write the ECC data: {e}")))
    };
    for (i, chunk) in entries.chunks(per).enumerate() {
        for (copy, base) in [(0u8, lay.table_a), (1u8, lay.table_b)] {
            wr(
                base + i as u64,
                &encode_table_block(p, h.set_id, i as u64, copy, chunk),
            )?;
        }
    }
    let hb = h.encode();
    wr(0, &hb)?;
    wr(lay.last_header, &hb)?;
    Ok(())
}

pub(crate) fn set_id(digest: &[u8; 32], p: &Params, kind: Kind) -> u64 {
    let mut v = digest.to_vec();
    v.extend_from_slice(&p.layer_blocks.to_le_bytes());
    v.extend_from_slice(&p.parity_layers.to_le_bytes());
    v.push(kind as u8);
    let h = sha256(&v);
    u64::from_le_bytes([h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]])
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Create a sidecar ECC file `out` for `image`.
pub fn create_sidecar(
    image: &Path,
    out: &Path,
    opts: &CreateOptions,
    ctl: &Control,
) -> Result<CreateReport, Error> {
    let start = Instant::now();
    let (img, len) = open_input("image", image)?;
    let p = Params::choose(len, opts.block_size, opts.roots)?;
    let nf = NewFile::create(out, opts.overwrite)?;
    let digest = file_digest(&img, 0, len, None, ctl)?
        .ok_or_else(|| Error::Io("the image is shorter than when the run started".into()))?;
    let t_enc = Instant::now();
    let (dc, pc) = encode(
        &p,
        &Target {
            img: &img,
            img_off: 0,
            area: &nf.file,
            area_off: 0,
        },
        ctl,
    )?;
    let enc_s = t_enc.elapsed().as_secs_f64();
    let h = Header {
        kind: Kind::Sidecar,
        params: p,
        set_id: set_id(&digest, &p, Kind::Sidecar),
        area_start: 0,
        digest,
        created_unix: now_unix(),
        creator: opts.creator.clone(),
    };
    let mut entries = dc;
    entries.extend_from_slice(&pc);
    write_metadata(&h, &entries, &nf.file, 0)?;
    ctl.check()?;
    nf.commit()?;
    let lay = p.layout();
    let ecc_bytes = lay.total * u64::from(p.block_size);
    let secs = start.elapsed().as_secs_f64();
    Ok(CreateReport {
        kind: Kind::Sidecar,
        output: out.display().to_string(),
        params: p,
        layout: lay,
        redundancy_percent: p.redundancy() * 100.0,
        ecc_bytes,
        output_bytes: ecc_bytes,
        digest: hex(&digest),
        capacity_blocks: None,
        seconds: secs,
        encode_seconds: enc_s,
        encode_mb_per_s: len as f64 / 1e6 / enc_s.max(1e-9),
        mb_per_s: len as f64 / 1e6 / secs.max(1e-9),
        threads: ctl.workers(),
        kernel: crate::simd::kernel_name(),
    })
}

/// Medium capacities in 2048-byte sectors, for `augment`. The values are the
/// smallest common recordable capacity of each kind (DVD: the DVD+R value, which
/// is below DVD-R; BD: formatted with the default spare areas).
pub const MEDIA: &[(&str, u64, &str)] = &[
    ("cd74", 333_000, "CD-R 74 min (650 MB)"),
    ("cd", 359_847, "CD-R 80 min (700 MB)"),
    ("dvd", 2_295_104, "DVD±R single layer (4.7 GB)"),
    ("dvd-dl", 4_171_712, "DVD±R dual layer (8.5 GB)"),
    (
        "bd",
        11_826_176,
        "BD-R single layer (25 GB, default spare areas)",
    ),
    (
        "bd-dl",
        23_652_352,
        "BD-R dual layer (50 GB, default spare areas)",
    ),
];

/// Capacity in blocks of a named medium.
pub fn medium_capacity(name: &str) -> Option<u64> {
    MEDIA.iter().find(|m| m.0 == name).map(|m| m.1)
}

/// The most parity layers that fit: the layout for an image of `image_bytes`
/// (a multiple of 2048) augmented to at most `capacity_blocks` 2048-byte blocks,
/// with at most `max_roots` roots (default 170, 200 %). Fails if not even
/// `min_roots` fit.
pub fn plan_augment(
    image_bytes: u64,
    capacity_blocks: u64,
    min_roots: u16,
    max_roots: u16,
) -> Result<Params, Error> {
    if !image_bytes.is_multiple_of(2048) {
        return Err(Error::Invalid(format!(
            "an augmented image needs whole 2048-byte sectors; the image has {image_bytes} bytes"
        )));
    }
    let d = image_bytes / 2048;
    let mut best = None;
    for m in (min_roots.max(1)..=max_roots.min(254)).rev() {
        let p = Params::choose(image_bytes, 2048, m)?;
        if d + p.layout().total <= capacity_blocks {
            best = Some(p);
            break;
        }
    }
    best.ok_or_else(|| {
        let need = Params::choose(image_bytes, 2048, min_roots.max(1))
            .map(|p| d + p.layout().total)
            .unwrap_or(0);
        Error::Invalid(format!(
            "the image ({d} sectors) leaves too little room on a medium of {capacity_blocks} \
             sectors: {min_roots} roots need {need} sectors. Use a larger medium or a sidecar \
             file (ecc create)"
        ))
    })
}

/// Options of [`augment`].
#[derive(Debug, Clone)]
pub struct AugmentOptions {
    /// Medium capacity in 2048-byte sectors; the output never exceeds it.
    pub capacity_blocks: u64,
    /// Use exactly this many roots instead of the most that fit.
    pub roots: Option<u16>,
    /// Fewest roots accepted (default 8).
    pub min_roots: u16,
    /// Most roots used (default 170, i.e. 200 %).
    pub max_roots: u16,
    /// Creator string.
    pub creator: String,
    /// Replace an existing output.
    pub overwrite: bool,
}

impl AugmentOptions {
    /// Defaults for a medium of `capacity_blocks` sectors.
    pub fn new(capacity_blocks: u64) -> Self {
        AugmentOptions {
            capacity_blocks,
            roots: None,
            min_roots: 8,
            max_roots: 170,
            creator: CreateOptions::default().creator,
            overwrite: false,
        }
    }
}

/// Write `out`: the image followed by its ECC area, as large as fits on the
/// medium. The image's file system is unchanged (its size fields still describe
/// the original data); readers that know nothing of the ECC ignore the extra
/// sectors. This is the API mastering and burning call.
pub fn augment(
    image: &Path,
    out: &Path,
    opts: &AugmentOptions,
    ctl: &Control,
) -> Result<CreateReport, Error> {
    let start = Instant::now();
    let (img, len) = open_input("image", image)?;
    let p = match opts.roots {
        Some(m) => {
            let p = plan_augment(len, u64::MAX, m, m)?;
            if p.data_blocks + p.layout().total > opts.capacity_blocks {
                return Err(Error::Invalid(format!(
                    "{m} roots need {} sectors, the medium holds {}",
                    p.data_blocks + p.layout().total,
                    opts.capacity_blocks
                )));
            }
            p
        }
        None => plan_augment(len, opts.capacity_blocks, opts.min_roots, opts.max_roots)?,
    };
    if crate::augmented::detect_in(&img, len).is_some() {
        return Err(Error::Invalid(format!(
            "{} already carries a drivesalvage ECC area",
            image.display()
        )));
    }
    let nf = NewFile::create(out, opts.overwrite)?;
    let digest = file_digest(&img, 0, len, Some(&nf.file), ctl)?
        .ok_or_else(|| Error::Io("the image is shorter than when the run started".into()))?;
    let area_off = len;
    let t_enc = Instant::now();
    let (dc, pc) = encode(
        &p,
        &Target {
            img: &img,
            img_off: 0,
            area: &nf.file,
            area_off,
        },
        ctl,
    )?;
    let enc_s = t_enc.elapsed().as_secs_f64();
    let h = Header {
        kind: Kind::Augmented,
        params: p,
        set_id: set_id(&digest, &p, Kind::Augmented),
        area_start: p.data_blocks,
        digest,
        created_unix: now_unix(),
        creator: opts.creator.clone(),
    };
    let mut entries = dc;
    entries.extend_from_slice(&pc);
    write_metadata(&h, &entries, &nf.file, area_off)?;
    ctl.check()?;
    nf.commit()?;
    let lay = p.layout();
    let ecc_bytes = lay.total * 2048;
    let secs = start.elapsed().as_secs_f64();
    Ok(CreateReport {
        kind: Kind::Augmented,
        output: out.display().to_string(),
        params: p,
        layout: lay,
        redundancy_percent: p.redundancy() * 100.0,
        ecc_bytes,
        output_bytes: len + ecc_bytes,
        digest: hex(&digest),
        capacity_blocks: Some(opts.capacity_blocks),
        seconds: secs,
        encode_seconds: enc_s,
        encode_mb_per_s: len as f64 / 1e6 / enc_s.max(1e-9),
        mb_per_s: len as f64 / 1e6 / secs.max(1e-9),
        threads: ctl.workers(),
        kernel: crate::simd::kernel_name(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redundancy_names() {
        assert_eq!(parse_redundancy("normal"), Ok(32));
        assert_eq!(parse_redundancy("high"), Ok(64));
        assert_eq!(parse_redundancy("20"), Ok(20));
        assert_eq!(parse_redundancy("20r"), Ok(20));
        assert_eq!(parse_redundancy("14.3%"), Ok(32));
        assert_eq!(parse_redundancy("200%"), Ok(170));
        assert!(parse_redundancy("0").is_err());
        assert!(parse_redundancy("255").is_err());
        assert!(parse_redundancy("x%").is_err());
        assert!(parse_redundancy("").is_err());
    }

    #[test]
    fn augment_plan_fills_the_medium() {
        // 30 MB image on a CD: capped at 170 roots.
        let p = plan_augment(14_832 * 2048, 359_847, 8, 170).unwrap();
        assert_eq!(p.parity_layers, 170);
        // A 4 GB image on a single-layer DVD: as many roots as fit.
        let d = 2_000_000u64;
        let p = plan_augment(d * 2048, 2_295_104, 8, 170).unwrap();
        assert!(d + p.layout().total <= 2_295_104);
        let more = Params::choose(d * 2048, 2048, p.parity_layers + 1).unwrap();
        assert!(d + more.layout().total > 2_295_104);
        // Too full.
        assert!(plan_augment(2_290_000 * 2048, 2_295_104, 8, 170).is_err());
        assert!(plan_augment(1000, 2_295_104, 8, 170).is_err());
    }
}
