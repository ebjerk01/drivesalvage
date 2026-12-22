// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage vdrive probe`: load an image into the virtual optical drive
//! (`drivesalvage-vdrive`) and run the same queries as `optical identify`
//! against it, in process. Nothing is attached to the system: no device node, no
//! kernel module, no root.
//!
//! Provenance: original code; the queries are `optical identify`'s.

use std::fmt::Write as _;
use std::path::PathBuf;

use serde::Serialize;

use drivesalvage_vdrive::{
    in_process, DriveConfig, MediaKind, Medium, Replay, SampleChoice, VirtualDrive,
};

use crate::optical::{probe, render_identify, DriveReport};
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// `vdrive probe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeArgs {
    pub image: PathBuf,
    /// Captured evidence to replay: a sample store or a ddrescue mapfile.
    pub replay: Option<PathBuf>,
    pub sample: SampleChoice,
    pub media: Option<MediaKind>,
    pub json: bool,
}

/// Parses the arguments after `vdrive`; `None` asks for help.
pub fn parse(args: &[String]) -> Result<Option<ProbeArgs>, String> {
    let mut it = args.iter().map(String::as_str);
    match it.next() {
        Some("probe") => {}
        Some("-h" | "--help") => return Ok(None),
        Some(s) => return Err(format!("vdrive: unknown subcommand '{s}' (expected probe)")),
        None => return Err("vdrive: missing subcommand (probe)".into()),
    }
    let mut image = None;
    let mut replay = None;
    let mut sample = SampleChoice::Rotate;
    let mut media = None;
    let mut json = false;
    while let Some(w) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .map(str::to_string)
                .ok_or_else(|| format!("vdrive probe: {flag} needs a value"))
        };
        match w {
            "--json" => json = true,
            "--replay" => replay = Some(PathBuf::from(value(w)?)),
            "--sample" => {
                let v = value(w)?;
                sample = SampleChoice::parse(&v).ok_or_else(|| {
                    format!("vdrive probe: --sample '{v}' (expected rotate, N or seed:N)")
                })?;
            }
            "--media" => {
                let v = value(w)?;
                media = Some(MediaKind::parse(&v).ok_or_else(|| {
                    format!("vdrive probe: --media '{v}' (expected cd, cdr, dvd or bd)")
                })?);
            }
            "-h" | "--help" => return Ok(None),
            f if f.starts_with('-') && f != "-" => {
                return Err(format!("vdrive probe: unknown option '{f}'"))
            }
            p if image.is_none() => image = Some(PathBuf::from(p)),
            p => return Err(format!("vdrive probe: unexpected argument '{p}'")),
        }
    }
    let image = image.ok_or("vdrive probe: missing <IMAGE>")?;
    Ok(Some(ProbeArgs {
        image,
        replay,
        sample,
        media,
        json,
    }))
}

#[derive(Serialize)]
struct ProbeOut<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    image: String,
    media: MediaKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    replay: Option<String>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    notes: &'a [String],
    result: &'a DriveReport,
}

/// Opens the image (and the replay) as a medium.
pub fn load(a: &ProbeArgs) -> Result<Medium, String> {
    crate::files::regular_input("image", &a.image)?;
    let mut m = Medium::open(&a.image, a.media).map_err(|e| e.to_string())?;
    if let Some(p) = &a.replay {
        crate::files::regular_input("replay evidence", p)?;
        let r = Replay::open(p, m.layout(), a.sample).map_err(|e| e.to_string())?;
        m.set_replay(r).map_err(|e| e.to_string())?;
    }
    Ok(m)
}

/// `vdrive probe` with parsed arguments.
pub fn probe_image(a: &ProbeArgs) -> Done {
    let m = match load(a) {
        Ok(m) => m,
        Err(e) => return Done::fail(e),
    };
    let kind = m.kind();
    let capacity = m.capacity();
    let notes = m.notes().to_vec();
    let replay = m.replay().map(Replay::summary);
    let mut dev = in_process(VirtualDrive::with_medium(DriveConfig::default(), m));
    let r = match probe::probe(&mut dev) {
        Ok(r) => r,
        Err(e) => return Done::fail(e),
    };
    let out = if a.json {
        to_json(&ProbeOut {
            tool: TOOL,
            version: VERSION,
            command: "vdrive probe",
            image: a.image.display().to_string(),
            media: kind,
            replay,
            notes: &notes,
            result: &r,
        })
    } else {
        let mut o = String::new();
        line(
            &mut o,
            "Virtual drive",
            "in process; nothing attached to the system",
        );
        line(
            &mut o,
            "Media",
            format!("{} ({capacity} blocks)", kind.name()),
        );
        line(&mut o, "Replay", replay.as_deref().unwrap_or("off"));
        for n in &notes {
            line(&mut o, "Note", n);
        }
        let _ = write!(o, "{}", render_identify(&a.image, &r));
        o
    };
    Done {
        out,
        err: String::new(),
        code: u8::from(!r.errors.is_empty()),
    }
}

/// `vdrive ...`: parse and run. Every subcommand but `probe` is a system
/// virtual drive command (`vdrive_os`, Linux only).
pub fn run(args: &[String]) -> Done {
    if !matches!(
        args.first().map(String::as_str),
        None | Some("probe" | "-h" | "--help")
    ) {
        #[cfg(target_os = "linux")]
        return match crate::vdrive_os::parse(args) {
            Ok(c) => crate::vdrive_os::run_cmd(&c),
            Err(e) => Done {
                out: String::new(),
                err: format!("{e}\n\n{}", crate::args::HELP),
                code: 2,
            },
        };
        #[cfg(not(target_os = "linux"))]
        return Done::fail("vdrive: system virtual drives are only implemented on Linux");
    }
    match parse(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some(a)) => probe_image(&a),
        Err(e) => Done {
            out: String::new(),
            err: format!("{e}\n\n{}", crate::args::HELP),
            code: 2,
        },
    }
}

#[cfg(test)]
mod tests {
    //! The real optical pipeline (probe, reader, merge) against the virtual drive
    //! replaying captured evidence.

    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    use drivesalvage_cdsector::synth::{random_sector, Rng};
    use drivesalvage_cdsector::{BitOrder, Mode, SECTOR_SIZE};
    use drivesalvage_image::{BlockStatus, Mapfile};
    use drivesalvage_merge::{c2_set, ReadSample, SampleStore, SourceId};
    use drivesalvage_transport::allow_mmc::MMC_ALLOW_LIST;
    use drivesalvage_vdrive::{in_process, DriveConfig, Replay, SampleChoice, VirtualDrive};
    use serde_json::Value;

    use super::*;
    use crate::optical::{merge, read_with, MergeArgs, ModeArg, ReadArgs};
    use crate::testutil::TempDir;

    const S: usize = SECTOR_SIZE;
    const SECTORS: usize = 60;

    /// A 60-sector Mode 1 CUE/BIN; returns the cue path and the sectors.
    fn disc(dir: &TempDir) -> (PathBuf, Vec<u8>) {
        let mut rng = Rng::new(21);
        let bin: Vec<u8> = (0..SECTORS as i32)
            .flat_map(|l| random_sector(&mut rng, Mode::Mode1, l))
            .collect();
        fs::write(dir.join("disc.bin"), &bin).unwrap();
        let cue = dir.join("disc.cue");
        fs::write(
            &cue,
            "FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n",
        )
        .unwrap();
        (cue, bin)
    }

    fn smeared(good: &[u8], range: std::ops::Range<usize>) -> ReadSample {
        let mut b = good.to_vec();
        let mut c2 = vec![0u8; 294];
        for i in range {
            b[i] ^= 0xA5;
            c2_set(&mut c2, i, true);
        }
        ReadSample::data(
            0,
            1,
            SourceId::new("captured", 0, "read-cd-raw-c2"),
            b,
            Some(c2),
        )
    }

    /// Evidence from a damaged disc: LBA 10 only ever read with C2-flagged
    /// errors (in different places each time), LBAs 20 and 21 never read, LBA 30
    /// failed once and then read clean.
    fn evidence(path: &Path, bin: &[u8]) {
        let src = || SourceId::new("captured", 0, "read-cd-raw-c2");
        let sector = |l: usize| &bin[l * S..(l + 1) * S];
        let mut st = SampleStore::create(path, S).unwrap();
        for range in [40..700, 900..1600, 1700..2300] {
            let mut s = smeared(sector(10), range);
            s.lba = 10;
            st.append(&s).unwrap();
        }
        for lba in [20, 21] {
            st.append(&ReadSample::failed(lba, 1, src(), Some((3, 0x11, 0))))
                .unwrap();
        }
        st.append(&ReadSample::failed(30, 1, src(), Some((3, 0x11, 0))))
            .unwrap();
        st.append(&ReadSample::data(
            30,
            2,
            src(),
            sector(30).to_vec(),
            Some(vec![0; 294]),
        ))
        .unwrap();
        st.sync().unwrap();
    }

    fn statuses(map: &Path) -> Vec<char> {
        let m = Mapfile::parse(&fs::read_to_string(map).unwrap()).unwrap();
        let mut out = Vec::new();
        for b in &m.blocks {
            for _ in 0..b.size / S as u64 {
                out.push(match b.status {
                    BlockStatus::Finished => '+',
                    _ => '-',
                });
            }
        }
        out
    }

    #[test]
    fn optical_pipeline_against_replaying_vdrive() {
        let dir = TempDir::new("vdrive-e2e");
        let (cue, bin) = disc(&dir);
        let captured = dir.join("captured.dsm");
        evidence(&captured, &bin);

        let mut m = Medium::open(&cue, None).unwrap();
        let r = Replay::open(&captured, m.layout(), SampleChoice::Rotate).unwrap();
        m.set_replay(r).unwrap();
        let mut t = in_process(VirtualDrive::with_medium(DriveConfig::default(), m));

        let store = dir.join("read.dsm");
        let a = ReadArgs {
            device: cue.clone(),
            store: store.clone(),
            project: None,
            mode: ModeArg::Auto,
            range: None,
            passes: 3,
            reverse_retries: false,
            chunk: None,
            no_c2: false,
            c2_block: false,
            c2_order: BitOrder::MsbFirst,
            c2_shift: 0,
            read12: false,
            max_samples: None,
            timeout_s: 30,
            json: true,
            drive_state: Default::default(),
            strategy: Default::default(),
        };
        let d = read_with(&mut t, &a, Some(65_536), &|| false, &mut |_| {});
        assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
        let v: Value = serde_json::from_str(&d.out).unwrap();
        let r = &v["result"];
        assert_eq!(r["method"], "read-cd-raw-c2", "{r}");
        assert_eq!(r["sectors"], SECTORS);
        assert_eq!(
            r["unrecovered_ranges"],
            serde_json::json!([[20, 22]]),
            "{r}"
        );
        let names: BTreeSet<&str> = MMC_ALLOW_LIST.iter().map(|e| e.name).collect();
        assert!(t.sent().iter().all(|n| names.contains(n)));

        // The read store holds what the drive returned, C2 included.
        let (mut rs, _) = SampleStore::open_read_only(&store).unwrap();
        let s10 = rs.samples(10).unwrap();
        assert!(s10.len() >= 2, "LBA 10 was re-read");
        assert!(s10
            .iter()
            .all(|s| s.c2().is_some_and(|c| c.iter().any(|&b| b != 0))));
        drop(rs);

        let mg = MergeArgs {
            store: store.clone(),
            out: dir.join("out.bin"),
            map: dir.join("out.map"),
            report: None,
            user_data: false,
            range: None,
            no_address_check: false,
            agree: None,
            json: true,
        };
        let d = merge(&mg);
        assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
        let img = fs::read(&mg.out).unwrap();
        assert_eq!(img.len(), SECTORS * S);
        let st = statuses(&mg.map);
        assert_eq!(st.len(), SECTORS);
        for lba in 0..SECTORS {
            if lba == 20 || lba == 21 {
                assert_eq!(st[lba], '-', "LBA {lba}");
            } else {
                assert_eq!(st[lba], '+', "LBA {lba}");
                assert_eq!(
                    img[lba * S..(lba + 1) * S],
                    bin[lba * S..(lba + 1) * S],
                    "LBA {lba}"
                );
            }
        }
    }

    #[test]
    fn probe_command() {
        let dir = TempDir::new("vdrive-probe");
        let (cue, bin) = disc(&dir);
        let args = |extra: &[&str]| {
            let mut v = vec!["probe".to_string(), cue.display().to_string()];
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        let d = run(&args(&["--json"]));
        assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
        let v: Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["command"], "vdrive probe");
        assert_eq!(v["media"], "cd-rom");
        assert!(v.get("replay").is_none());
        let r = &v["result"];
        assert_eq!(r["inquiry"]["vendor"], "DSALVAGE");
        assert_eq!(r["ready"], true);
        assert_eq!(r["summary"]["c2_pointers"], false);
        assert_eq!(r["errors"], serde_json::json!([]));

        let captured = dir.join("captured.dsm");
        evidence(&captured, &bin);
        let d = run(&args(&[
            "--replay",
            captured.to_str().unwrap(),
            "--sample",
            "seed:7",
        ]));
        assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
        assert!(d.out.contains("sample choice seed:7"), "{}", d.out);
        assert!(d.out.contains("DSALVAGE"), "{}", d.out);

        assert_eq!(run(&args(&["--media", "floppy"])).code, 2);
        assert_eq!(run(&["probe".to_string()]).code, 2);
        assert_eq!(run(&args(&["--media", "dvd"])).code, 1);
        assert_eq!(
            parse(&args(&["--media", "bd", "--sample", "2"])).unwrap(),
            Some(ProbeArgs {
                image: cue.clone(),
                replay: None,
                sample: SampleChoice::Fixed(2),
                media: Some(MediaKind::BdRom),
                json: false,
            })
        );
    }
}
