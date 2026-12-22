// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage audio compare SOURCE RIP`: is a rip sample-exact with its
//! source? Finds the shift between them and compares every sample at it
//! ([`drivesalvage_audio::compare`]).
//!
//! Provenance: original code over `drivesalvage_audio::compare`.

use std::path::PathBuf;

use drivesalvage_audio::compare::{compare, open, Comparison, Options};
use serde::Serialize;

use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

pub const HELP: &str = "\
Usage:
    drivesalvage audio compare <SOURCE> <RIP> [--max-shift N] [--shift N] [--json]

Compares the audio of a rip with its source, sample by sample, after finding
the shift between them. Each side is a WAV or FLAC file, raw PCM (16-bit
stereo little-endian), a folder of WAV/FLAC track files (name order), or a
disc image (.cue, .ccd and other image formats: the audio tracks in order).

  --max-shift N   largest shift searched, in samples (default 6000)
  --shift N       compare at this shift (rip sample = source sample + N)

The shift is reported as the rip against the source: +6 means the rip's
audio comes 6 samples later. Samples only one side has (at the edges) are
listed apart and are not differences. Exit status 0 when every compared
sample matches, 1 otherwise.
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareArgs {
    pub source: PathBuf,
    pub rip: PathBuf,
    pub options: Options,
    pub json: bool,
}

/// Parses the arguments after `compare`; `None` for `--help`.
pub fn parse(args: &[String]) -> Result<Option<CompareArgs>, String> {
    let mut o = Options::default();
    let mut json = false;
    let mut pos = Vec::new();
    let mut it = args.iter();
    while let Some(w) = it.next() {
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v.to_string())),
            _ => (w.as_str(), None),
        };
        let mut value = |n: &str| -> Result<String, String> {
            match &inline {
                Some(v) => Ok(v.clone()),
                None => it.next().cloned().ok_or(format!("{n} needs a value")),
            }
        };
        match flag {
            "-h" | "--help" => return Ok(None),
            "--json" => json = true,
            "--max-shift" => {
                let v = value("--max-shift")?;
                o.max_shift =
                    v.parse()
                        .ok()
                        .filter(|n| (0..=441_000).contains(n))
                        .ok_or(format!(
                            "--max-shift must be 0 to 441000 samples, not '{v}'"
                        ))?;
            }
            "--shift" => {
                let v = value("--shift")?;
                o.shift = Some(
                    v.trim_start_matches('+')
                        .parse()
                        .ok()
                        .filter(|n: &i64| n.abs() <= 441_000)
                        .ok_or(format!(
                            "--shift must be -441000 to 441000 samples, not '{v}'"
                        ))?,
                );
            }
            f if f.starts_with('-') && f.len() > 1 => {
                return Err(format!("audio compare: unknown option '{f}'"))
            }
            _ => pos.push(PathBuf::from(w)),
        }
    }
    match <[PathBuf; 2]>::try_from(pos) {
        Ok([source, rip]) => Ok(Some(CompareArgs {
            source,
            rip,
            options: o,
            json,
        })),
        Err(_) => Err("audio compare needs <SOURCE> and <RIP>".into()),
    }
}

fn time(samples: u64) -> String {
    let s = samples / 44_100;
    format!(
        "{}:{:02}.{:03}",
        s / 60,
        s % 60,
        samples % 44_100 * 1000 / 44_100
    )
}

/// The text report.
pub fn render(c: &Comparison) -> String {
    let mut o = String::new();
    for (label, s) in [("Source", &c.source), ("Rip", &c.rip)] {
        line(
            &mut o,
            label,
            format!(
                "{} ({:?}, {} file{}, {} samples, {})",
                s.path,
                s.kind,
                s.files,
                if s.files == 1 { "" } else { "s" },
                s.samples,
                time(s.samples)
            ),
        );
    }
    let shift = if !c.shift_found {
        "not found: no stretch of the source appears in the rip within the searched range; \
         compared at 0"
            .to_string()
    } else if c.shift_samples == 0 {
        "0 samples".into()
    } else {
        format!(
            "{:+} samples (the rip's audio comes {} samples {})",
            c.shift_samples,
            c.shift_samples.unsigned_abs(),
            if c.shift_samples > 0 {
                "later"
            } else {
                "earlier"
            }
        )
    };
    line(&mut o, "Shift", shift);
    line(
        &mut o,
        "Compared",
        format!("{} samples", c.compared_samples),
    );
    for (label, s) in [("Source only", &c.source), ("Rip only", &c.rip)] {
        if s.uncompared.lead + s.uncompared.tail > 0 {
            line(
                &mut o,
                label,
                format!(
                    "{} samples at the start, {} at the end",
                    s.uncompared.lead, s.uncompared.tail
                ),
            );
        }
    }
    line(
        &mut o,
        "Differences",
        format!(
            "{} samples ({} of them silence in the rip)",
            c.mismatched_samples, c.zeroed_samples
        ),
    );
    for r in c.mismatch_ranges.iter().take(20) {
        line(
            &mut o,
            "  at source",
            format!(
                "samples {}..{} ({} to {}, {} samples)",
                r[0],
                r[1],
                time(r[0]),
                time(r[1]),
                r[1] - r[0]
            ),
        );
    }
    if c.mismatch_ranges.len() > 20 || c.more_ranges {
        line(
            &mut o,
            "  ...",
            "more ranges (all of the first 100 in --json)",
        );
    }
    line(
        &mut o,
        "Result",
        if c.identical {
            "identical: every compared sample matches".to_string()
        } else if !c.shift_found {
            "not comparable: the shift was not found (another recording, or --max-shift too \
             small)"
                .to_string()
        } else {
            format!("different: {} samples differ", c.mismatched_samples)
        },
    );
    o
}

#[derive(Serialize)]
struct Out<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    result: &'a Comparison,
}

/// `audio compare ...`.
pub fn run(args: &[String]) -> Done {
    let a = match parse(args) {
        Ok(None) => return Done::ok(HELP.into()),
        Ok(Some(a)) => a,
        Err(e) => {
            return Done {
                out: String::new(),
                err: format!("{e}\n\n{HELP}"),
                code: 2,
            }
        }
    };
    let c = match open(&a.source)
        .and_then(|s| Ok((s, open(&a.rip)?)))
        .and_then(|(s, r)| compare(s, r, a.options))
    {
        Ok(c) => c,
        Err(e) => return Done::fail(e),
    };
    let out = if a.json {
        to_json(&Out {
            tool: TOOL,
            version: VERSION,
            command: "audio compare",
            result: &c,
        })
    } else {
        render(&c)
    };
    Done {
        out,
        err: String::new(),
        code: u8::from(!c.identical),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_and_runs() {
        let a = parse(&s(&["a.wav", "b.flac", "--shift=+6", "--json"]))
            .unwrap()
            .unwrap();
        assert_eq!(a.options.shift, Some(6));
        assert!(a.json);
        assert_eq!(parse(&s(&["--help"])), Ok(None));
        for bad in [
            &["a"][..],
            &["a", "b", "c"],
            &["a", "b", "--max-shift", "-1"],
        ] {
            assert!(parse(&s(bad)).is_err(), "{bad:?}");
        }

        let dir = TempDir::new("acompare");
        let mut pcm = Vec::new();
        let mut z = 7u64;
        for _ in 0..44_100 {
            z = z.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            pcm.extend_from_slice(&((z >> 33) as u32).to_le_bytes());
        }
        let mut rip = vec![0u8; 24];
        rip.extend_from_slice(&pcm[..pcm.len() - 24]);
        let (sp, rp) = (dir.join("s.raw"), dir.join("r.raw"));
        std::fs::write(&sp, &pcm).unwrap();
        std::fs::write(&rp, &rip).unwrap();
        let d = run(&s(&[sp.to_str().unwrap(), rp.to_str().unwrap()]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(
            d.out
                .contains("+6 samples (the rip's audio comes 6 samples later)"),
            "{}",
            d.out
        );
        assert!(d.out.contains("identical"));
        let d = run(&s(&[
            sp.to_str().unwrap(),
            rp.to_str().unwrap(),
            "--shift",
            "0",
            "--json",
        ]));
        assert_eq!(d.code, 1);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["result"]["shift_samples"], 0);
        assert!(v["result"]["mismatched_samples"].as_u64().unwrap() > 40_000);
    }
}
