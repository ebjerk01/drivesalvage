// SPDX-License-Identifier: GPL-3.0-or-later
//! End to end against the simulated camcorder: capture, scene split,
//! recovery, AVI and MP4, with ffprobe/ffmpeg as black-box oracles where
//! they are installed (the checks that need them are skipped otherwise).
//!
//! Provenance: our own tests; ffmpeg and ffprobe are run as black-box oracles.

use std::path::{Path, PathBuf};
use std::process::Command;

use drivesalvage_core::Policy;
use drivesalvage_dv::capture::{self, CaptureOptions, Event};
use drivesalvage_dv::dif::System;
use drivesalvage_dv::info::{self, Info};
use drivesalvage_dv::scene::Cut;
use drivesalvage_dv::synth::{color_for, SynthTape, TapeSpec};
use drivesalvage_dv::{convert, project, recover};
use drivesalvage_firewire::sim::{SimBus, SimConfig};
use drivesalvage_firewire::{Bus, Camcorder};

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tmp(name: &str) -> Tmp {
    let d = std::env::temp_dir().join(format!("dv-e2e-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Tmp(d)
}

fn sim(spec: TapeSpec, cfg: SimConfig) -> SimBus {
    SimBus::new(cfg, Box::new(SynthTape::new(spec)))
}

fn camera(bus: &mut SimBus, policy: Policy) -> Camcorder<'_, SimBus> {
    let n = bus.nodes().unwrap().into_iter().find(|n| !n.local).unwrap();
    Camcorder::new(bus, n, policy)
}

fn have(tool: &str) -> bool {
    let ok = Command::new(tool)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("{tool} not installed: oracle checks skipped");
    }
    ok
}

fn probe(path: &Path, extra: &[&str]) -> serde_json::Value {
    let o = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-of",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .args(extra)
        .arg(path)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "ffprobe {}: {}",
        path.display(),
        String::from_utf8_lossy(&o.stderr)
    );
    serde_json::from_slice(&o.stdout).unwrap()
}

fn streams<'a>(v: &'a serde_json::Value, kind: &str) -> Vec<&'a serde_json::Value> {
    v["streams"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["codec_type"] == kind)
        .collect()
}

fn run_capture(
    bus: &mut SimBus,
    o: &CaptureOptions,
    policy: Policy,
) -> (capture::CaptureReport, Vec<Event>) {
    let mut cam = camera(bus, policy);
    let mut events = Vec::new();
    let r = capture::capture(&mut cam, o, &|| false, &mut |e| events.push(e));
    // Shown when a test fails.
    eprintln!(
        "{}",
        std::fs::read_to_string(o.out.join("worklog.txt")).unwrap_or_default()
    );
    let r = r.expect("capture");
    eprintln!("stopped: {}", r.stopped_because);
    (r, events)
}

fn opts(out: PathBuf) -> CaptureOptions {
    CaptureOptions {
        out,
        from_start: true,
        ..CaptureOptions::default()
    }
}

/// Nothing outside the allow-list ever reached the camera: no RECORD (C2h),
/// INPUT SIGNAL MODE (79h), LOAD MEDIUM (C1h), POWER (B2h), VENDOR (00h).
fn assert_only_allowed(bus: &SimBus) {
    assert_eq!(bus.stats.forbidden, 0);
    for &(ctype, _subunit, opcode, _) in &bus.stats.commands {
        assert!(
            ![0xC2, 0x79, 0xC1, 0xB2, 0x00].contains(&opcode),
            "sent opcode {opcode:02X} ctype {ctype}"
        );
    }
}

/// The tape position of every frame of each scene, for the demo tape.
fn demo_scene_positions(n: u64, fps: u64) -> Vec<std::ops::Range<u64>> {
    vec![
        0..n,
        n..2 * n,
        2 * n..3 * n,
        3 * n + 2 * fps..4 * n + 2 * fps,
    ]
}

#[test]
fn clean_pal_tape_captures_bit_exact_scenes() {
    let t = tmp("pal");
    let spec = TapeSpec::demo(System::Pal, 2, false);
    let tape = SynthTape::new(spec.clone());
    let mut bus = sim(
        spec,
        SimConfig {
            start_pos: 120,
            ..SimConfig::default()
        },
    );
    let mut o = opts(t.0.join("tape"));
    o.avi = true;
    o.riff_limit = 4 << 20;
    let (r, events) = run_capture(&mut bus, &o, Policy::ReadOnlyWithTapeMotion);
    assert_only_allowed(&bus);
    assert!(!bus.is_playing(), "the tape is stopped at the end");
    assert_eq!(r.scenes.len(), 4, "{:#?}", r.scenes);
    let cuts: Vec<Cut> = r.scenes.iter().map(|s| s.cut).collect();
    assert_eq!(cuts[0], Cut::First);
    assert_eq!(cuts[1], Cut::DateJump);
    assert_eq!(cuts[3], Cut::AfterBlank);
    assert_eq!(r.damaged_frames, 0);
    assert_eq!(r.frames, 200);
    assert!(
        r.stopped_because.contains("blank") || r.stopped_because.contains("end"),
        "{}",
        r.stopped_because
    );
    assert!(events.iter().any(|e| matches!(e, Event::Scene { .. })));
    assert!(
        r.scenes[0].file.starts_with("scenes/2004-07-14_15-32-10"),
        "{}",
        r.scenes[0].file
    );
    assert_eq!(r.scenes[2].aspect.map(|a| a.name()), Some("16:9"));
    assert_eq!(
        r.scenes[3].audio.map(|a| (a.rate, a.bits, a.channels)),
        Some((32000, 12, 4))
    );

    // Every frame, byte for byte, where it belongs.
    for (s, range) in r.scenes.iter().zip(demo_scene_positions(50, 25)) {
        let data = std::fs::read(o.out.join(&s.file)).unwrap();
        assert_eq!(
            data.len() as u64,
            (range.end - range.start) * 144_000,
            "{}",
            s.file
        );
        for (k, pos) in range.enumerate() {
            assert!(
                data[k * 144_000..(k + 1) * 144_000] == tape.clean_frame(pos)[..],
                "{} frame {k} (tape {pos})",
                s.file
            );
        }
    }
    // The project and info agree.
    let (p, index) = project::load(&o.out).unwrap();
    assert_eq!(index.len(), 200);
    assert_eq!(p.passes.len(), 1);
    let Info::Dv(fi) = info::info(&o.out.join(&r.scenes[0].file), &|| false).unwrap() else {
        panic!()
    };
    assert_eq!((fi.frames, fi.scenes.len(), fi.damaged_frames), (50, 1, 0));
    let Info::Project(pi) = info::info(&o.out, &|| false).unwrap() else {
        panic!()
    };
    assert_eq!(pi.frames, 200);
    // AVI written in several RIFF segments.
    assert_eq!(r.avi_files.len(), 4);
    let segs = drivesalvage_dv::avi::riff_chunks(&o.out.join(&r.avi_files[0])).unwrap();
    assert!(segs.len() >= 2, "{segs:?}");
    let Info::Dv(ai) = info::info(&o.out.join(&r.avi_files[0]), &|| false).unwrap() else {
        panic!()
    };
    assert_eq!((ai.container, ai.frames), ("avi", 50));
    assert!(o.out.join("worklog.txt").exists());

    if !have("ffprobe") || !have("ffmpeg") {
        return;
    }
    // ffprobe: frame counts, size, aspect, audio.
    for (k, s) in r.scenes.iter().enumerate() {
        let v = probe(&o.out.join(&s.file), &["-count_frames"]);
        let vs = streams(&v, "video");
        assert_eq!(vs[0]["codec_name"], "dvvideo");
        assert_eq!(vs[0]["height"], 576);
        assert_eq!(vs[0]["nb_read_frames"], "50", "{}", s.file);
        let dar = if k == 2 { "16:9" } else { "4:3" };
        assert_eq!(vs[0]["display_aspect_ratio"], dar, "{}", s.file);
        let a = streams(&v, "audio");
        assert!(!a.is_empty(), "{}: no audio", s.file);
        let rate = if k == 3 { "32000" } else { "48000" };
        assert_eq!(a[0]["sample_rate"], rate, "{}", s.file);
    }
    let v = probe(&o.out.join(&r.avi_files[0]), &["-count_frames"]);
    assert_eq!(streams(&v, "video")[0]["nb_read_frames"], "50");
    assert_eq!(streams(&v, "audio")[0]["codec_name"], "pcm_s16le");
    // The decoder hears the recorded tones: scene 1 is 16-bit 48 kHz (440 Hz,
    // exact), scene 4 12-bit 32 kHz (1000 Hz, within the 12-bit step), the
    // right channel at half the left's amplitude (±1 for float rounding).
    for (scene, hz, tol) in [(0usize, 440.0, 1i32), (3, 1000.0, 40)] {
        let o2 = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "dv", "-i"])
            .arg(o.out.join(&r.scenes[scene].file))
            .args(["-map", "0:a:0", "-f", "s16le", "-acodec", "pcm_s16le", "-"])
            .output()
            .unwrap();
        assert!(
            o2.status.success(),
            "{}",
            String::from_utf8_lossy(&o2.stderr)
        );
        let pcm: Vec<i16> = o2
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        let rate = if scene == 3 { 32000.0 } else { 48000.0 };
        assert!(pcm.len() >= 2 * 4000, "{} samples", pcm.len());
        for (i, lr) in pcm.as_chunks::<2>().0.iter().take(4000).enumerate() {
            let v = (8000.0 * (2.0 * std::f64::consts::PI * hz * i as f64 / rate).sin()) as i16;
            let (l, rr) = (i32::from(lr[0]), i32::from(lr[1]));
            assert!(
                (l - i32::from(v)).abs() <= tol && (rr - i32::from(v / 2)).abs() <= tol,
                "scene {scene} sample {i}: {l}/{rr}, expected {v}/{}",
                v / 2
            );
        }
    }
    // The decoder sees each frame's colour, which encodes its tape position.
    let dec = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "dv", "-i"])
        .arg(o.out.join(&r.scenes[1].file))
        .args([
            "-vf",
            "scale=8:8:flags=neighbor",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv444p",
            "-",
        ])
        .output()
        .unwrap();
    assert!(
        dec.status.success(),
        "{}",
        String::from_utf8_lossy(&dec.stderr)
    );
    assert_eq!(dec.stdout.len(), 50 * 192);
    for (k, f) in dec.stdout.chunks(192).enumerate() {
        let (y, u, v) = (
            i32::from(f[36]),
            i32::from(f[64 + 36]),
            i32::from(f[128 + 36]),
        );
        let pos = (0..1600u64)
            .min_by_key(|&p| {
                let c = color_for(p);
                (y - (128 + i32::from(c.0) / 2)).abs()
                    + (v - (128 + i32::from(c.1) / 2)).abs()
                    + (u - (128 + i32::from(c.2) / 2)).abs()
            })
            .unwrap();
        assert_eq!(pos, 50 + k as u64, "decoded frame {k}: Y {y} U {u} V {v}");
    }
}

#[test]
fn damaged_tape_recovers_over_passes() {
    let t = tmp("damaged");
    let spec = TapeSpec::demo(System::Pal, 4, true);
    let tape = SynthTape::new(spec.clone());
    let mut bus = sim(spec, SimConfig::default());
    let o = opts(t.0.join("tape"));
    let (r, _) = run_capture(&mut bus, &o, Policy::ReadOnlyWithTapeMotion);
    assert_eq!(r.scenes.len(), 4, "{:#?}", r.scenes);
    assert!(r.damaged_frames >= 30, "damaged {}", r.damaged_frames);
    let positions = demo_scene_positions(100, 25);
    let check = |label: &str| {
        // Every frame not marked damaged is exactly the recorded frame.
        let (p, index) = project::load(&o.out).unwrap();
        let mut clean = 0;
        for rec in &index {
            let s = &p.scenes[rec.scene as usize];
            let pos = positions[rec.scene as usize].start + u64::from(rec.off);
            let f = project::read_frame(&o.out.join(&s.file), rec.off, 144_000).unwrap();
            // Tape 250..260 has unreadable subcode (no time code), which no
            // error flag reports; its picture and sound are intact.
            if (250..260).contains(&pos) {
                assert!(rec.tc.is_none() && rec.rec.is_some(), "{label}: {rec:?}");
                continue;
            }
            if !rec.damaged() {
                assert!(
                    f == tape.clean_frame(pos),
                    "{label}: frame {} (tape {pos}) differs",
                    rec.i
                );
                clean += 1;
            }
        }
        clean
    };
    let clean_before = check("capture");
    let mut cam = camera(&mut bus, Policy::ReadOnlyWithTapeMotion);
    let mut events = Vec::new();
    let rep = recover::recover(
        &mut cam,
        &o.out,
        &recover::RecoverOptions::default(),
        &|| false,
        &mut |e| events.push(e),
    )
    .expect("recover");
    drop(cam);
    assert_only_allowed(&bus);
    eprintln!("{}", serde_json::to_string_pretty(&rep).unwrap());
    assert_eq!(rep.damaged_frames_before, r.damaged_frames);
    assert!(rep.passes_run >= 1);
    assert!(rep.frames_fully_repaired > 0);
    assert!(rep.damaged_frames_after < rep.damaged_frames_before);
    assert_eq!(rep.conflicts, 0, "misaligned frames were merged");
    let clean_after = check("recover");
    assert_eq!(clean_after as u64, 400 - 10 - rep.damaged_frames_after);
    assert!(clean_after > clean_before);
    let (p, _) = project::load(&o.out).unwrap();
    assert_eq!(p.passes.len() as u32, 1 + rep.passes_run);
    assert!(o.out.join("passes/pass-002.dv").exists());
    // A second run continues numbering and never overwrites.
    let mut cam = camera(&mut bus, Policy::ReadOnlyWithTapeMotion);
    let rep2 = recover::recover(
        &mut cam,
        &o.out,
        &recover::RecoverOptions {
            passes: 1,
            ..Default::default()
        },
        &|| false,
        &mut |_| {},
    )
    .unwrap();
    drop(cam);
    assert!(rep2.damaged_frames_after <= rep.damaged_frames_after);
    check("second recover");
    // The head clog (tape 150..162) heals completely after a few replays;
    // the permanent part of the dropout (tape 33..58) stays damaged.
    let (_, index) = project::load(&o.out).unwrap();
    assert!(
        index[150..162].iter().all(|r| !r.damaged()),
        "head clog left damage"
    );
    assert!(index[33..58].iter().any(|r| r.damaged()));
    eprintln!(
        "{}",
        std::fs::read_to_string(o.out.join("worklog.txt")).unwrap_or_default()
    );
}

#[test]
fn ntsc_tape_with_point_to_point_connection_and_bus_reset() {
    let t = tmp("ntsc");
    let spec = TapeSpec::demo(System::Ntsc, 2, false);
    let mut bus = sim(
        spec,
        SimConfig {
            self_broadcast: false,
            bus_resets_at: vec![4.0],
            ..SimConfig::default()
        },
    );
    let mut o = opts(t.0.join("tape"));
    o.avi = true;
    o.riff_limit = 2 << 20;
    let (r, _) = run_capture(&mut bus, &o, Policy::ReadOnlyWithTapeMotion);
    assert_only_allowed(&bus);
    assert_eq!(bus.stats.bus_resets, 1);
    assert!(
        bus.stats.pcr_locks >= 3,
        "connect, restore, disconnect: {}",
        bus.stats.pcr_locks
    );
    assert_eq!(r.system, Some(System::Ntsc));
    assert_eq!(r.scenes.len(), 4, "{:#?}", r.scenes);
    assert!(r.frames >= 4 * 60 - 2, "{}", r.frames);
    if have("ffprobe") {
        let v = probe(&o.out.join(&r.avi_files[0]), &["-count_frames"]);
        let vs = streams(&v, "video");
        assert_eq!(vs[0]["height"], 480);
        assert_eq!(vs[0]["nb_read_frames"], r.scenes[0].frames.to_string());
    }
}

#[test]
fn manual_playback_needs_no_tape_motion_permission() {
    let t = tmp("manual");
    let mut bus = sim(TapeSpec::demo(System::Pal, 2, false), SimConfig::default());
    // The operator presses PLAY on the camera (here: through the sim).
    camera(&mut bus, Policy::ReadOnlyWithTapeMotion)
        .play()
        .unwrap();
    let before = bus.stats.commands.len();
    let mut o = opts(t.0.join("tape"));
    o.from_start = false;
    o.control = false;
    o.max_seconds = Some(1.0);
    let (r, _) = run_capture(&mut bus, &o, Policy::ReadOnly);
    assert_eq!(r.frames, 25);
    assert_eq!(bus.stats.pcr_locks, 0);
    assert!(
        bus.is_playing(),
        "capture without control leaves the tape alone"
    );
    // Only status commands after the PLAY above.
    assert!(
        bus.stats.commands[before..].iter().all(|c| c.0 != 0),
        "{:?}",
        &bus.stats.commands[before..]
    );
}

#[test]
fn read_only_policy_cannot_capture_with_control() {
    let t = tmp("ro");
    let mut bus = sim(TapeSpec::demo(System::Pal, 1, false), SimConfig::default());
    let mut cam = camera(&mut bus, Policy::ReadOnly);
    let e =
        capture::capture(&mut cam, &opts(t.0.join("tape")), &|| false, &mut |_| {}).unwrap_err();
    drop(cam);
    assert!(
        e.to_lowercase().contains("refused") || e.contains("policy"),
        "{e}"
    );
    assert!(
        bus.stats.commands.iter().all(|c| c.0 != 0),
        "a CONTROL command was sent"
    );
}

#[test]
fn hdv_capture_writes_a_transport_stream() {
    let t = tmp("hdv");
    let mut bus = sim(TapeSpec::hdv(3), SimConfig::default());
    let o = opts(t.0.join("tape"));
    let (r, _) = run_capture(&mut bus, &o, Policy::ReadOnlyWithTapeMotion);
    assert_only_allowed(&bus);
    assert_eq!(r.kind, drivesalvage_dv::assemble::StreamKind::Hdv);
    let (p, _) = project::load(&o.out).unwrap();
    let file = o.out.join(p.hdv_file.expect("m2t"));
    let Info::Ts(ts) = info::info(&file, &|| false).unwrap() else {
        panic!()
    };
    assert_eq!((ts.bad_sync, ts.cc_errors, ts.trailing_bytes), (0, 0, 0));
    assert!(ts.packets >= 75 * 290, "{}", ts.packets);
}

#[test]
fn stop_request_ends_capture_cleanly() {
    let t = tmp("stop");
    let mut bus = sim(TapeSpec::demo(System::Pal, 4, false), SimConfig::default());
    let o = opts(t.0.join("tape"));
    let mut cam = camera(&mut bus, Policy::ReadOnlyWithTapeMotion);
    let mut n = 0;
    let stop = std::cell::Cell::new(false);
    let r = capture::capture(&mut cam, &o, &|| stop.get(), &mut |e| {
        if let Event::Progress { .. } = e {
            n += 1;
            if n == 3 {
                stop.set(true);
            }
        }
    })
    .unwrap();
    drop(cam);
    assert!(
        r.stopped_because.contains("operator") || r.stopped_because.contains("stop"),
        "{}",
        r.stopped_because
    );
    assert!(r.frames > 0 && r.frames < 400);
    assert!(!bus.is_playing());
    // Never overwrite an existing project.
    let mut cam = camera(&mut bus, Policy::ReadOnlyWithTapeMotion);
    assert!(capture::capture(&mut cam, &o, &|| false, &mut |_| {})
        .unwrap_err()
        .contains("exists"));
}

#[test]
fn project_converts_to_mp4() {
    if !have("ffmpeg") || !have("ffprobe") {
        return;
    }
    let t = tmp("mp4");
    let mut bus = sim(TapeSpec::demo(System::Pal, 1, false), SimConfig::default());
    let o = opts(t.0.join("tape"));
    let (r, _) = run_capture(&mut bus, &o, Policy::ReadOnlyWithTapeMotion);
    assert_eq!(r.scenes.len(), 4);
    let co = convert::ConvertOptions {
        preset: "veryfast".into(),
        ..Default::default()
    };
    let jobs = convert::plan(&o.out, &co).unwrap();
    assert_eq!(jobs.len(), 4);
    let mut ticks = 0;
    let rep = convert::convert(&jobs, &co, &|| false, &mut |_| ticks += 1).unwrap();
    assert_eq!((rep.converted, rep.failed), (4, 0), "{rep:#?}");
    for (k, j) in jobs.iter().enumerate() {
        let v = probe(&j.dst, &[]);
        let vs = streams(&v, "video");
        assert_eq!(vs[0]["codec_name"], "h264");
        assert_eq!(
            vs[0]["display_aspect_ratio"],
            if k == 2 { "16:9" } else { "4:3" }
        );
        let a = streams(&v, "audio");
        assert_eq!(a[0]["codec_name"], "aac");
        let d: f64 = v["format"]["duration"].as_str().unwrap().parse().unwrap();
        assert!((d - 1.0).abs() < 0.15, "{}: {d}", j.dst.display());
        assert!(
            v["format"]["tags"]["creation_time"]
                .as_str()
                .is_some_and(|s| s.starts_with("200")),
            "{v}"
        );
        assert!(!PathBuf::from(format!("{}.partial", j.dst.display())).exists());
    }
    // A second run skips what exists.
    let rep = convert::convert(&jobs, &co, &|| false, &mut |_| {}).unwrap();
    assert_eq!((rep.converted, rep.skipped), (0, 4));
}
