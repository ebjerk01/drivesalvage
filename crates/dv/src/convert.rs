// SPDX-License-Identifier: GPL-3.0-or-later
//! `dv convert`: DV to MP4 (H.264 + AAC) through ffmpeg, an optional
//! external backend. The DV files stay the archive; MP4 is for watching and
//! sharing.
//!
//! Per DV file (or each scene of a capture project): deinterlace (DV is
//! interlaced, bottom field first; `bwdif` by default, `yadif`, or none), set
//! the display aspect ratio from the VAUX flags (4:3 or 16:9 — DV's pixels
//! are not square), encode H.264 (libx264, CRF 18) and AAC, and carry the
//! recording date as `creation_time`. Output goes to `NAME.mp4.partial`
//! first and is moved into place only when ffmpeg succeeded; an existing
//! file is never replaced unless `force`. Cancellation kills ffmpeg and
//! removes the partial file.
//!
//! Provenance: original code. ffmpeg is an optional external program, run as a
//! black box with its documented command-line options; its source was not read.
//! The aspect ratio comes from the VAUX source control pack ([`crate::packs`]).

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde::Serialize;

use crate::dif::System;
use crate::frame;
use crate::packs::{Aspect, RecDateTime};
use crate::project;

/// Deinterlacing filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Deinterlace {
    Bwdif,
    Yadif,
    None,
}

impl Deinterlace {
    pub fn parse(s: &str) -> Option<Deinterlace> {
        match s {
            "bwdif" => Some(Deinterlace::Bwdif),
            "yadif" => Some(Deinterlace::Yadif),
            "none" | "off" => Some(Deinterlace::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConvertOptions {
    pub deinterlace: Deinterlace,
    pub crf: u8,
    pub preset: String,
    pub audio_kbps: u32,
    /// Which stereo pair to use (1 or 2; 12-bit tapes can have two).
    pub audio_pair: u8,
    /// Output folder (default: `mp4/` in a project, the source's folder for
    /// a file).
    pub out: Option<PathBuf>,
    pub force: bool,
    /// ffmpeg to run (default: `$DRIVESALVAGE_FFMPEG` or `ffmpeg` on PATH).
    pub ffmpeg: Option<PathBuf>,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        ConvertOptions {
            deinterlace: Deinterlace::Bwdif,
            crf: 18,
            preset: "medium".into(),
            audio_kbps: 192,
            audio_pair: 1,
            out: None,
            force: false,
            ffmpeg: None,
        }
    }
}

/// One file to convert.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Job {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub system: System,
    pub aspect: Aspect,
    pub rec: Option<RecDateTime>,
    pub frames: u64,
}

/// Progress of the conversion.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConvertProgress {
    pub job: usize,
    pub jobs: usize,
    pub file: String,
    pub seconds_done: f64,
    pub seconds_total: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobResult {
    pub src: String,
    pub dst: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConvertReport {
    pub ffmpeg: String,
    pub files: Vec<JobResult>,
    pub converted: usize,
    pub failed: usize,
    pub skipped: usize,
    pub stopped: bool,
}

/// The ffmpeg to use, if any.
pub fn find_ffmpeg(o: &ConvertOptions) -> Option<PathBuf> {
    if let Some(p) = &o.ffmpeg {
        return Some(p.clone());
    }
    if let Some(p) = std::env::var_os("DRIVESALVAGE_FFMPEG") {
        return Some(PathBuf::from(p));
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join("ffmpeg"))
        .find(|p| p.is_file())
}

fn first_frame_facts(path: &Path) -> Result<(System, Aspect, Option<RecDateTime>, u64), String> {
    use std::io::Read;
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let mut buf = vec![0u8; System::Pal.frame_bytes()];
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    let sys = crate::dif::header_system(&buf[..n])
        .ok_or_else(|| format!("{}: not a raw DV file", path.display()))?;
    let info = frame::analyze(&buf[..sys.frame_bytes().min(n)]);
    let aspect = info
        .as_ref()
        .and_then(|i| i.aspect)
        .unwrap_or(Aspect::FourThree);
    let rec = info.and_then(|i| i.rec);
    Ok((sys, aspect, rec, len / sys.frame_bytes() as u64))
}

/// The files to convert for `input` (a `.dv` file or a capture project).
pub fn plan(input: &Path, o: &ConvertOptions) -> Result<Vec<Job>, String> {
    let mut srcs = Vec::new();
    let out_dir = if input.is_dir() {
        let (p, _) = project::load(input)?;
        if p.scenes.is_empty() {
            return Err("the project has no DV scenes to convert".into());
        }
        srcs.extend(p.scenes.iter().map(|s| input.join(&s.file)));
        o.out.clone().unwrap_or_else(|| input.join("mp4"))
    } else {
        srcs.push(input.to_path_buf());
        o.out
            .clone()
            .unwrap_or_else(|| input.parent().map(Path::to_path_buf).unwrap_or_default())
    };
    let mut jobs = Vec::new();
    for src in srcs {
        let (system, aspect, rec, frames) = first_frame_facts(&src)?;
        let stem = src
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "video".into());
        jobs.push(Job {
            dst: out_dir.join(format!("{stem}.mp4")),
            src,
            system,
            aspect,
            rec,
            frames,
        });
    }
    Ok(jobs)
}

/// ffmpeg arguments for a job, writing to `tmp`.
pub fn ffmpeg_args(j: &Job, o: &ConvertOptions, tmp: &Path) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner",
        "-nostdin",
        "-nostats",
        "-loglevel",
        "error",
        "-f",
        "dv",
        "-i",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.push(j.src.to_string_lossy().into_owned());
    a.extend([
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        format!("0:a:{}?", o.audio_pair.saturating_sub(1)),
    ]);
    let dar = match j.aspect {
        Aspect::FourThree => "4/3",
        Aspect::SixteenNine => "16/9",
    };
    let mut vf = match o.deinterlace {
        // DV is bottom field first on both systems.
        Deinterlace::Bwdif => "bwdif=mode=send_frame:parity=bff:deint=all,".to_string(),
        Deinterlace::Yadif => "yadif=mode=send_frame:parity=bff:deint=all,".to_string(),
        Deinterlace::None => String::new(),
    };
    vf.push_str(&format!("setdar={dar}"));
    a.extend(["-vf".into(), vf]);
    a.extend(
        [
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            &o.preset,
            "-crf",
            &o.crf.to_string(),
            "-c:a",
            "aac",
            "-b:a",
            &format!("{}k", o.audio_kbps),
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    if let Some(r) = j.rec {
        a.extend(["-metadata".into(), format!("creation_time={}", r.iso())]);
    }
    a.extend(
        [
            "-movflags",
            "+faststart",
            "-progress",
            "pipe:1",
            "-f",
            "mp4",
            "-y",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    a.push(tmp.to_string_lossy().into_owned());
    a
}

fn partial_name(dst: &Path) -> PathBuf {
    let mut s = dst.as_os_str().to_owned();
    s.push(".partial");
    PathBuf::from(s)
}

/// Convert the jobs one after the other.
pub fn convert(
    jobs: &[Job],
    o: &ConvertOptions,
    stop: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(ConvertProgress),
) -> Result<ConvertReport, String> {
    let ffmpeg = find_ffmpeg(o).ok_or(
        "ffmpeg was not found: install it (e.g. `sudo apt install ffmpeg`) or set DRIVESALVAGE_FFMPEG; the captured .dv files are complete without it",
    )?;
    let mut rep = ConvertReport {
        ffmpeg: ffmpeg.display().to_string(),
        files: Vec::new(),
        converted: 0,
        failed: 0,
        skipped: 0,
        stopped: false,
    };
    for (k, j) in jobs.iter().enumerate() {
        if stop() {
            rep.stopped = true;
            break;
        }
        let mut res = JobResult {
            src: j.src.display().to_string(),
            dst: j.dst.display().to_string(),
            ok: false,
            error: None,
            bytes: 0,
        };
        if j.dst.exists() && !o.force {
            res.error = Some("exists (use --force to replace)".into());
            rep.skipped += 1;
            rep.files.push(res);
            continue;
        }
        if let Some(d) = j.dst.parent() {
            if !d.as_os_str().is_empty() {
                fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
            }
        }
        let tmp = partial_name(&j.dst);
        let total = j.frames as f64 / j.system.fps();
        match run_one(&ffmpeg, j, o, &tmp, stop, &mut |done| {
            progress(ConvertProgress {
                job: k + 1,
                jobs: jobs.len(),
                file: j.dst.display().to_string(),
                seconds_done: done,
                seconds_total: total,
            })
        }) {
            Ok(()) => {
                let placed = if o.force {
                    fs::rename(&tmp, &j.dst)
                } else {
                    fs::hard_link(&tmp, &j.dst).and_then(|_| fs::remove_file(&tmp))
                };
                match placed {
                    Ok(()) => {
                        res.ok = true;
                        res.bytes = fs::metadata(&j.dst).map(|m| m.len()).unwrap_or(0);
                        rep.converted += 1;
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&tmp);
                        res.error = Some(format!("cannot move the result into place: {e}"));
                        rep.failed += 1;
                    }
                }
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if stop() {
                    rep.stopped = true;
                }
                res.error = Some(e);
                rep.failed += 1;
            }
        }
        rep.files.push(res);
        if rep.stopped {
            break;
        }
    }
    Ok(rep)
}

fn run_one(
    ffmpeg: &Path,
    j: &Job,
    o: &ConvertOptions,
    tmp: &Path,
    stop: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(f64),
) -> Result<(), String> {
    let mut child = Command::new(ffmpeg)
        .args(ffmpeg_args(j, o, tmp))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", ffmpeg.display()))?;
    let out = child.stdout.take().expect("piped");
    let err = child.stderr.take().expect("piped");
    let (tx, rx) = mpsc::channel::<f64>();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some(v) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = v.trim().parse::<i64>() {
                    let _ = tx.send(us.max(0) as f64 / 1e6);
                }
            }
        }
    });
    let errs = std::thread::spawn(move || {
        let mut s = String::new();
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            if s.len() < 4000 {
                s.push_str(&line);
                s.push('\n');
            }
        }
        s
    });
    let status = loop {
        if stop() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            let _ = errs.join();
            return Err("stopped by the operator".into());
        }
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(t) => progress(t),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break child.wait().map_err(|e| e.to_string())?;
            }
        }
        if let Ok(Some(s)) = child.try_wait() {
            break s;
        }
    };
    let _ = reader.join();
    let msg = errs.join().unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        let first = msg.lines().next().unwrap_or("").trim();
        let hint = if msg.contains("libx264") || msg.contains("Unknown encoder") {
            " (this ffmpeg lacks libx264; install a full ffmpeg build)"
        } else {
            ""
        };
        Err(format!("ffmpeg failed ({status}): {first}{hint}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_carry_aspect_deinterlace_and_date() {
        let j = Job {
            src: "a.dv".into(),
            dst: "a.mp4".into(),
            system: System::Pal,
            aspect: Aspect::SixteenNine,
            rec: RecDateTime::from_epoch(0).into(),
            frames: 25,
        };
        let a = ffmpeg_args(&j, &ConvertOptions::default(), Path::new("a.mp4.partial")).join(" ");
        assert!(
            a.contains("bwdif=mode=send_frame:parity=bff:deint=all,setdar=16/9"),
            "{a}"
        );
        assert!(a.contains("creation_time=1970-01-01T00:00:00"), "{a}");
        assert!(a.contains("-map 0:a:0?"), "{a}");
        assert!(a.ends_with("-f mp4 -y a.mp4.partial"), "{a}");
    }
}
