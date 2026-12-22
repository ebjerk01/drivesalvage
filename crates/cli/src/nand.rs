// SPDX-License-Identifier: GPL-3.0-or-later
//! `nand reconstruct` and `nand synth`: the offline NAND pipeline on files.
//!
//! Provenance: original code over `drivesalvage-nand` (written from public
//! textbooks and papers; see that crate's docs). The demo geometry and layout are
//! our own choice and imitate no particular controller.
//!
//! Inputs must be regular files (a device path is refused before it is opened).
//! Outputs are created with `O_EXCL`: an existing file is never overwritten, and an
//! output that resolves to an input is refused.

use std::fmt::Write as _;
use std::path::Path;

use serde_json::json;

use drivesalvage_nand::bch::BchParams;
use drivesalvage_nand::dump::{parse_metadata, Dump};
use drivesalvage_nand::layout::{Geometry, Interleave, PageLayout, UnitOrder};
use drivesalvage_nand::prng::SplitMix64;
use drivesalvage_nand::reconstruct::{
    reconstruct as rebuild, Descramble, Mapping, ReconstructConfig, Report,
};
use drivesalvage_nand::scramble::Scrambler;
use drivesalvage_nand::synth::{generate, logical_image, ErrorModel, SynthConfig};
use drivesalvage_nand::xorkey::EstimateOptions;

use crate::args::{DescrambleMode, InterleaveMode, MappingMode, ReconstructArgs, SynthArgs};
use crate::files::{check_new_output, read_regular, read_regular_text, regular_input, write_new};
use crate::{to_json, Done, TOOL, VERSION};

/// Largest metadata file read.
const MAX_METADATA: u64 = 1 << 20;

/// Largest dump read into memory. The pipeline holds the dump and the image in
/// memory; streaming is future work.
const MAX_DUMP: u64 = 16 << 30;

fn config(a: &ReconstructArgs) -> ReconstructConfig {
    ReconstructConfig {
        interleave: Interleave {
            order: match a.interleave {
                InterleaveMode::ChipFirst => UnitOrder::ChipFirst,
                InterleaveMode::PlaneFirst => UnitOrder::PlaneFirst,
            },
        },
        descramble: match a.descramble {
            DescrambleMode::None => Descramble::None,
            DescrambleMode::StaticEstimate => {
                Descramble::EstimateStatic(EstimateOptions::default())
            }
            DescrambleMode::PageInBlockEstimate => {
                Descramble::EstimatePageInBlock(EstimateOptions::default())
            }
        },
        mapping: match a.mapping {
            MappingMode::Ftl => Mapping::SpareFtl,
            MappingMode::Static => Mapping::Static,
        },
        ..ReconstructConfig::default()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The reconstruction report as JSON.
fn report_json(r: &Report) -> serde_json::Value {
    json!({
        "total_pages": r.total_pages,
        "erased_pages": r.erased_pages,
        "programmed_pages": r.programmed_pages,
        "clean_chunks": r.clean_chunks,
        "corrected_chunks": r.corrected_chunks,
        "corrected_bits": r.corrected_bits,
        "uncorrectable": r.uncorrectable.iter().map(|u| json!({
            "page_index": u.page_index,
            "phys": {
                "chip": u.phys.chip,
                "die": u.phys.die,
                "plane": u.phys.plane,
                "block": u.phys.block,
                "page": u.phys.page,
            },
            "chunks": u.chunks,
            "record": u.record.map(|s| json!({"lpn": s.lpn, "seq": s.seq})),
        })).collect::<Vec<_>>(),
        "unattributed_pages": r.unattributed_pages,
        "stale_copies": r.stale_copies,
        "logical_pages": r.logical_pages,
        "logical_page_size": r.logical_page_size,
        "missing": r.missing,
        "uncorrectable_logical": r.uncorrectable_logical,
        "key_estimates": r.key_estimates.iter().map(|k| json!({
            "key_hex": hex(&k.key),
            "pages_considered": k.pages_considered,
            "exact_support": k.exact_support,
            "cluster_support": k.cluster_support,
            "mean_byte_agreement": k.mean_byte_agreement,
            "min_byte_agreement": k.min_byte_agreement,
            "confidence": k.confidence,
        })).collect::<Vec<_>>(),
    })
}

fn load_dump(a: &ReconstructArgs) -> Result<Dump, String> {
    let text = read_regular_text("metadata", &a.metadata, MAX_METADATA)?;
    let (geometry, layout) =
        parse_metadata(&text).map_err(|e| format!("{}: {e}", a.metadata.display()))?;
    let expected = geometry.total_bytes() as u64;
    let len = regular_input("dump", &a.dump)?.len();
    if len != expected {
        return Err(format!(
            "dump {} is {len} bytes but its metadata describes {expected} bytes",
            a.dump.display()
        ));
    }
    let bytes = read_regular("dump", &a.dump, MAX_DUMP)?;
    Dump::new(geometry, layout, bytes).map_err(|e| format!("{}: {e}", a.dump.display()))
}

/// `nand reconstruct`.
pub fn reconstruct(a: &ReconstructArgs) -> Done {
    let inputs = [a.dump.as_path(), a.metadata.as_path()];
    // Checked before the (possibly long) reconstruction, and again by O_EXCL when
    // the image is created.
    if let Err(e) = check_new_output("output", &a.out, &inputs) {
        return Done::fail(e);
    }
    let dump = match load_dump(a) {
        Ok(d) => d,
        Err(e) => return Done::fail(e),
    };
    let out = match rebuild(&dump, &config(a)) {
        Ok(o) => o,
        Err(e) => return Done::fail(format!("reconstruction failed: {e}")),
    };
    if let Err(e) = check_new_output("output", &a.out, &inputs)
        .and_then(|()| write_new("output", &a.out, &out.image))
    {
        return Done::fail(e);
    }
    let text = if a.json {
        to_json(&json!({
            "tool": TOOL,
            "version": VERSION,
            "command": "nand reconstruct",
            "dump": a.dump.display().to_string(),
            "metadata": a.metadata.display().to_string(),
            "output": a.out.display().to_string(),
            "bytes_written": out.image.len(),
            "report": report_json(&out.report),
        }))
    } else {
        format!(
            "wrote {} bytes to {}\n{}",
            out.image.len(),
            a.out.display(),
            out.report.summary()
        )
    };
    Done::ok(text)
}

/// The demo dump: 2 chips x 1 die x 2 planes x 8 blocks x 16 pages of 2048 + 64
/// bytes (512 pages, 1.08 MB).
fn demo_geometry() -> Geometry {
    Geometry {
        chips: 2,
        dies_per_chip: 1,
        planes_per_die: 2,
        blocks_per_plane: 8,
        pages_per_block: 16,
        page_size: 2048,
        spare_size: 64,
    }
}

/// Logical pages in the demo image, and how many are written a second time.
const DEMO_PAGES: usize = 300;
const DEMO_REWRITES: usize = 100;

/// File names written by `nand synth`.
pub const SYNTH_DUMP: &str = "dump.raw";
pub const SYNTH_META: &str = "dump.meta";
pub const SYNTH_EXPECTED: &str = "expected.img";

/// `nand synth`.
pub fn synth(a: &SynthArgs) -> Done {
    let g = demo_geometry();
    // Four 512-byte sectors per page, each with 2 metadata bytes and BCH(m=13, t=8)
    // parity right after it.
    let built = PageLayout::interleaved(&g, 4, 512, 2, BchParams::new(13, 8)).and_then(|layout| {
        let image = logical_image(DEMO_PAGES, layout.data_bytes(), 0.3, a.seed);
        let mut key = vec![0u8; layout.data_bytes()];
        SplitMix64::new(a.seed ^ 0x5EED_5C4A_3B1E_0F0F).fill_bytes(&mut key);
        let cfg = SynthConfig {
            geometry: g,
            layout,
            interleave: Interleave::default(),
            scrambler: Scrambler::StaticKey(key),
            rewrites: DEMO_REWRITES,
            first_seq: 1,
            seed: a.seed,
            errors: ErrorModel {
                correctable_chunk_rate: 0.2,
                ..ErrorModel::none()
            },
        };
        generate(&image, &cfg).map(|s| (image, s))
    });
    let (image, synth) = match built {
        Ok(x) => x,
        Err(e) => return Done::fail(format!("cannot generate the demo dump: {e}")),
    };
    // A new directory only: create_dir fails if anything exists at the path.
    if let Err(e) = std::fs::create_dir(&a.out) {
        return Done::fail(if e.kind() == std::io::ErrorKind::AlreadyExists {
            format!("refusing to use {}: it already exists", a.out.display())
        } else {
            format!("cannot create directory {}: {e}", a.out.display())
        });
    }
    let dir = a.out.as_path();
    let meta = synth.dump.metadata_text();
    let files: [(&str, &str, &[u8]); 3] = [
        ("dump", SYNTH_DUMP, synth.dump.bytes()),
        ("metadata", SYNTH_META, meta.as_bytes()),
        ("expected image", SYNTH_EXPECTED, &image),
    ];
    for (what, name, data) in files {
        if let Err(e) = write_new(what, &dir.join(name), data) {
            return Done::fail(e);
        }
    }
    Done::ok(synth_summary(
        dir,
        a.seed,
        &g,
        &synth.truth,
        synth.dump.bytes().len(),
        image.len(),
    ))
}

fn synth_summary(
    dir: &Path,
    seed: u64,
    g: &Geometry,
    truth: &drivesalvage_nand::synth::Truth,
    dump_len: usize,
    image_len: usize,
) -> String {
    let d = dir.display();
    let mut o = format!("wrote a synthetic NAND dump (seed {seed}) to {d}:\n");
    let _ =
        writeln!(
        o,
        "  {SYNTH_DUMP:<13}{dump_len} bytes: {} chips x {} die x {} planes x {} blocks x {} pages \
         of {}+{} bytes",
        g.chips, g.dies_per_chip, g.planes_per_die, g.blocks_per_plane, g.pages_per_block,
        g.page_size, g.spare_size
    );
    let _ = writeln!(
        o,
        "  {SYNTH_META:<13}geometry, page layout and BCH parameters"
    );
    let _ = writeln!(
        o,
        "  {SYNTH_EXPECTED:<13}{image_len} bytes: the logical image the dump holds"
    );
    let _ = writeln!(
        o,
        "{} logical pages, {} written twice (stale copies), XOR-scrambled with a static key, \
         {} correctable bit errors in {} chunks.",
        truth.logical_pages, DEMO_REWRITES, truth.correctable_bits, truth.correctable_chunks
    );
    let _ = writeln!(o, "Try:");
    let _ = writeln!(
        o,
        "  drivesalvage nand reconstruct {d}/{SYNTH_DUMP} {d}/{SYNTH_META} -o {d}/out.img \
         --descramble static-estimate"
    );
    let _ = writeln!(o, "  cmp {d}/out.img {d}/{SYNTH_EXPECTED}");
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::path::PathBuf;

    fn recon(dir: &Path, out: PathBuf) -> ReconstructArgs {
        ReconstructArgs {
            dump: dir.join(SYNTH_DUMP),
            metadata: dir.join(SYNTH_META),
            out,
            descramble: DescrambleMode::StaticEstimate,
            mapping: MappingMode::Ftl,
            interleave: InterleaveMode::ChipFirst,
            json: false,
        }
    }

    fn make_demo(tmp: &TempDir, seed: u64) -> PathBuf {
        let dir = tmp.join("demo");
        let d = synth(&SynthArgs {
            seed,
            out: dir.clone(),
        });
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(d.out.contains("nand reconstruct"), "{}", d.out);
        dir
    }

    #[test]
    fn synth_then_reconstruct_round_trips() {
        let tmp = TempDir::new("nand-rt");
        let dir = make_demo(&tmp, 7);
        let expected = std::fs::read(dir.join(SYNTH_EXPECTED)).unwrap();
        assert_eq!(expected.len(), DEMO_PAGES * 2048);
        assert_eq!(
            std::fs::metadata(dir.join(SYNTH_DUMP)).unwrap().len(),
            demo_geometry().total_bytes() as u64
        );

        let out = tmp.join("out.img");
        let d = reconstruct(&recon(&dir, out.clone()));
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(
            d.out
                .contains("image: 0 missing pages, 0 uncorrectable pages"),
            "{}",
            d.out
        );
        assert!(std::fs::read(&out).unwrap() == expected, "image differs");

        // JSON, into another new file.
        let out2 = tmp.join("out2.img");
        let d = reconstruct(&ReconstructArgs {
            json: true,
            ..recon(&dir, out2.clone())
        });
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["command"], "nand reconstruct");
        assert_eq!(v["bytes_written"], expected.len());
        assert_eq!(v["report"]["stale_copies"], DEMO_REWRITES);
        assert_eq!(v["report"]["key_estimates"].as_array().unwrap().len(), 1);
        assert_eq!(v["report"]["missing"].as_array().unwrap().len(), 0);

        // Without descrambling the data comes out scrambled, but is still written.
        let out3 = tmp.join("out3.img");
        let d = reconstruct(&ReconstructArgs {
            descramble: DescrambleMode::None,
            ..recon(&dir, out3.clone())
        });
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(std::fs::read(&out3).unwrap() != expected);
    }

    #[test]
    fn synth_is_deterministic_and_never_reuses_a_directory() {
        let tmp = TempDir::new("nand-synth");
        let dir = make_demo(&tmp, 42);
        let first = std::fs::read(dir.join(SYNTH_DUMP)).unwrap();
        let d = synth(&SynthArgs {
            seed: 42,
            out: dir.clone(),
        });
        assert_eq!(d.code, 1);
        assert!(d.err.contains("already exists"), "{}", d.err);
        assert_eq!(std::fs::read(dir.join(SYNTH_DUMP)).unwrap(), first);

        let other = tmp.join("again");
        assert_eq!(
            synth(&SynthArgs {
                seed: 42,
                out: other.clone()
            })
            .code,
            0
        );
        assert_eq!(std::fs::read(other.join(SYNTH_DUMP)).unwrap(), first);

        // An existing file at the path is refused too; a missing parent fails.
        std::fs::write(tmp.join("file"), b"x").unwrap();
        assert_eq!(
            synth(&SynthArgs {
                seed: 1,
                out: tmp.join("file")
            })
            .code,
            1
        );
        assert_eq!(std::fs::read(tmp.join("file")).unwrap(), b"x");
        assert_eq!(
            synth(&SynthArgs {
                seed: 1,
                out: tmp.join("no/such")
            })
            .code,
            1
        );
    }

    #[test]
    fn reconstruct_never_overwrites() {
        let tmp = TempDir::new("nand-nooverwrite");
        let dir = make_demo(&tmp, 3);
        let dump_before = std::fs::read(dir.join(SYNTH_DUMP)).unwrap();

        // An existing output.
        let existing = tmp.join("existing.img");
        std::fs::write(&existing, b"keep me").unwrap();
        let d = reconstruct(&recon(&dir, existing.clone()));
        assert_eq!(d.code, 1);
        assert!(d.err.contains("refusing to overwrite"), "{}", d.err);
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep me");

        // The output is the dump or the metadata, directly or by another path.
        for target in [
            dir.join(SYNTH_DUMP),
            dir.join(SYNTH_META),
            dir.join(".").join("..").join("demo").join(SYNTH_DUMP),
        ] {
            let d = reconstruct(&recon(&dir, target.clone()));
            assert_eq!(d.code, 1, "{}", target.display());
            assert!(d.err.contains("same file as the input"), "{}", d.err);
        }
        std::os::unix::fs::symlink(dir.join(SYNTH_DUMP), tmp.join("link.img")).unwrap();
        let d = reconstruct(&recon(&dir, tmp.join("link.img")));
        assert!(d.err.contains("same file as the input"), "{}", d.err);
        assert_eq!(std::fs::read(dir.join(SYNTH_DUMP)).unwrap(), dump_before);
    }

    #[test]
    fn bad_inputs_are_reported() {
        let tmp = TempDir::new("nand-bad");
        let dir = make_demo(&tmp, 5);
        // Metadata that does not parse.
        let meta = tmp.join("bad.meta");
        std::fs::write(&meta, "chips = two\n").unwrap();
        let d = reconstruct(&ReconstructArgs {
            metadata: meta,
            ..recon(&dir, tmp.join("o1"))
        });
        assert_eq!(d.code, 1);
        assert!(d.err.contains("dump metadata"), "{}", d.err);
        // A dump of the wrong size.
        let short = tmp.join("short.raw");
        std::fs::write(&short, [0xFFu8; 4096]).unwrap();
        let d = reconstruct(&ReconstructArgs {
            dump: short,
            ..recon(&dir, tmp.join("o2"))
        });
        assert_eq!(d.code, 1);
        assert!(d.err.contains("metadata describes"), "{}", d.err);
        // A directory instead of a dump.
        let d = reconstruct(&ReconstructArgs {
            dump: dir.clone(),
            ..recon(&dir, tmp.join("o3"))
        });
        assert!(d.err.contains("not a regular file"), "{}", d.err);
        for o in ["o1", "o2", "o3"] {
            assert!(!tmp.join(o).exists(), "{o} must not be created on failure");
        }
    }
}
