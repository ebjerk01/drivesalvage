// SPDX-License-Identifier: GPL-3.0-or-later
//! The human-readable rip log: drive, options, the table of contents, and per
//! track the CRCs, AccurateRip result and suspicious positions. The layout is
//! our own (in the spirit of the well-known secure-ripper logs, but not a copy
//! of any of them); the JSON report carries the same facts for programs.
//!
//! Provenance: original code. The log layout is our own design; no other
//! ripper's log format, text or code was copied. The values come from the rip
//! result ([`crate::session`]) and the checksums of [`crate::accuraterip`].

use std::fmt::Write as _;

use crate::rip::SPS;
use crate::session::{time, RipResult, TrackResult};

fn msf(lba: i64) -> String {
    let l = lba.max(0);
    format!("{:02}:{:02}.{:02}", l / 75 / 60, l / 75 % 60, l % 75)
}

fn ar_line(t: &TrackResult) -> String {
    match &t.accuraterip {
        Some(m) => match m.confidence() {
            Some(c) => format!(
                "accurately ripped (confidence {c} of {}) [{}]",
                m.total,
                if m.v2.is_some() { "v2" } else { "v1" }
            ),
            None if m.total > 0 => format!("not matched ({} submissions)", m.total),
            None => "not present in the database".into(),
        },
        None => "not checked".into(),
    }
}

/// Renders the log of a rip.
pub fn render(r: &RipResult) -> String {
    let mut s = String::new();
    let o = &r.options;
    let _ = writeln!(s, "drivesalvage {} audio rip log", r.version);
    let _ = writeln!(s);
    for w in &r.warnings {
        let _ = writeln!(s, "WARNING:          {w}");
    }
    if !r.warnings.is_empty() {
        let _ = writeln!(s);
    }
    let _ = writeln!(s, "Drive:            {}", r.drive.name());
    if let Some(e) = &r.drive.db_entry {
        let _ = writeln!(s, "Drive database:   {e}");
    }
    let _ = writeln!(
        s,
        "C2 pointers:      {}",
        match (r.drive.c2, r.read.c2_used) {
            (_, true) => "used",
            (true, false) => "reported but not used",
            (false, _) => "not supported",
        }
    );
    if r.drive.c2_unreliable {
        let _ = writeln!(
            s,
            "C2 reliability:   unreliable on this drive (drive database): errors can go unflagged"
        );
    }
    let _ = writeln!(s, "Read mode:        {}", o.mode.name());
    let _ = writeln!(s, "Read offset:      {:+} samples", o.offset);
    let _ = writeln!(
        s,
        "Over-read:        lead-in {}, lead-out {}",
        if r.read.lead_in_read {
            "read"
        } else {
            "not needed or not possible"
        },
        if r.read.lead_out_read {
            "read"
        } else {
            "not needed or not possible"
        }
    );
    if r.read.padded_start + r.read.padded_end > 0 {
        let _ = writeln!(
            s,
            "Padded:           {} samples at the start, {} at the end (silence; the drive cannot over-read)",
            r.read.padded_start, r.read.padded_end
        );
    }
    let _ = writeln!(
        s,
        "Re-reads:         up to {} reads per sector, {} agreeing C2-clean reads{}, cache defeat {} sectors",
        o.max_reads,
        o.confirm,
        if o.trust_c2 { " (C2 trusted)" } else { "" },
        o.cache_defeat
    );
    let _ = writeln!(s);
    let d = &r.disc;
    if let Some(p) = &d.performer {
        let _ = writeln!(s, "Performer:        {p}");
    }
    if let Some(t) = &d.title {
        let _ = writeln!(s, "Title:            {t}");
    }
    if let Some(m) = &d.mcn {
        let _ = writeln!(s, "Catalog (MCN):    {m}");
    } else if let Some(r) = &d.mcn_rejected {
        let _ = writeln!(
            s,
            "Catalog (MCN):    - (the drive's value was not accepted: {})",
            r.reason
        );
    }
    let _ = writeln!(
        s,
        "AccurateRip ID:   {}",
        r.accuraterip.id.file_name().trim_end_matches(".bin")
    );
    let _ = writeln!(s);
    let _ = writeln!(s, "Table of contents");
    let _ = writeln!(
        s,
        "  Track | Session | Type  |  Start   |  Length  | Start LBA | End LBA"
    );
    for t in &d.tracks {
        let _ = writeln!(
            s,
            "  {:>5} | {:>7} | {:5} | {} | {} | {:>9} | {:>7}",
            t.number,
            t.session,
            if t.audio { "audio" } else { "data" },
            msf(t.start),
            msf(t.sectors()),
            t.start,
            t.end - 1
        );
    }
    let _ = writeln!(s, "  Lead-out at LBA {}", d.leadout);
    let _ = writeln!(s);
    if let Some(h) = &r.htoa {
        let _ = writeln!(
            s,
            "Hidden track one audio: {} sectors, {}, peak {:.1} %{}",
            h.end - h.start,
            if h.silent { "silent" } else { "not silent" },
            h.peak_percent,
            h.file
                .as_ref()
                .map(|f| format!(", written to {f}"))
                .unwrap_or_default()
        );
        let _ = writeln!(s);
    }
    for t in &r.tracks {
        let info = d.track(t.number);
        let _ = writeln!(s, "Track {:02}", t.number);
        if let Some(f) = &t.file {
            let _ = writeln!(s, "  File:           {f}");
        }
        if let Some(i) = info {
            if let Some(x) = &i.title {
                let _ = writeln!(s, "  Title:          {x}");
            }
            // An absent or all-zero ISRC shows as "-"; a value the drive
            // reported that was not accepted is named in the JSON report
            // only (isrc_rejected), never shown as the ISRC.
            let x = i
                .isrc
                .as_deref()
                .filter(|x| crate::disc::assigned(x))
                .unwrap_or("-");
            match &i.isrc_rejected {
                Some(r) if x == "-" => {
                    let _ = writeln!(
                        s,
                        "  ISRC:           - (the drive's value was not accepted: {})",
                        r.reason
                    );
                }
                _ => {
                    let _ = writeln!(s, "  ISRC:           {x}");
                }
            }
            if i.pre_emphasis {
                let _ = writeln!(
                    s,
                    "  Pre-emphasis:   yes (the audio is stored as on the disc)"
                );
            }
        }
        if t.pregap_sectors > 0 {
            let _ = writeln!(s, "  Pre-gap:        {}", msf(t.pregap_sectors));
        }
        let _ = writeln!(s, "  Length:         {}", time((t.end - t.start) * SPS));
        let _ = writeln!(s, "  Peak level:     {:.1} %", t.peak_percent);
        if let Some(c) = &t.test_crc {
            let _ = writeln!(s, "  Test CRC:       {c}");
        }
        let _ = writeln!(s, "  Copy CRC:       {}", t.copy_crc);
        if let (Some(a), Some(b)) = (&t.accuraterip_v1, &t.accuraterip_v2) {
            let _ = writeln!(s, "  AccurateRip:    v1 {a}, v2 {b}: {}", ar_line(t));
        }
        for x in &t.suspicious {
            let _ = writeln!(
                s,
                "  Suspicious:     {} - {} ({} samples): {}",
                x.from, x.to, x.samples, x.reason
            );
        }
        let _ = writeln!(s, "  Status:         {}", t.status);
        let _ = writeln!(s);
    }
    if let Some(img) = &r.image {
        let _ = writeln!(
            s,
            "Image:            {img} (copy CRC {})",
            r.image_copy_crc.as_deref().unwrap_or("-")
        );
    }
    for c in &r.cue_sheets {
        let _ = writeln!(s, "Cue sheet:        {c}");
    }
    let rd = &r.read;
    let _ = writeln!(s);
    let _ = writeln!(
        s,
        "Read statistics:  {} sectors, {} READ CD commands, {} with C2 errors, {} test/copy mismatches, {} settled by re-reading, {} voted, {} unreadable, {} re-read rounds, {} verify passes ({} sectors differed), {:.1} s",
        rd.sectors,
        rd.read_commands,
        rd.c2_sectors,
        rd.mismatched_sectors,
        rd.settled_sectors,
        rd.voted_sectors,
        rd.failed_sectors,
        rd.rounds,
        rd.verify_passes,
        rd.verify_mismatched_sectors,
        rd.seconds
    );
    let ar = &r.accuraterip;
    let _ = writeln!(
        s,
        "AccurateRip:      {}",
        match (&ar.error, ar.looked_up, ar.found) {
            (Some(e), _, _) => format!("lookup failed: {e}"),
            (None, false, _) => "not looked up (use --accuraterip)".into(),
            (None, true, false) => "the disc is not in the database".into(),
            (None, true, true) => {
                let ok = r
                    .tracks
                    .iter()
                    .filter(|t| {
                        t.accuraterip
                            .as_ref()
                            .is_some_and(|m| m.confidence().is_some())
                    })
                    .count();
                format!("{ok} of {} tracks accurately ripped", r.tracks.len())
            }
        }
    );
    for n in d.notes.iter().chain(&r.notes) {
        let _ = writeln!(s, "Note:             {n}");
    }
    let _ = writeln!(s);
    let _ = writeln!(
        s,
        "Result:           {}",
        match r.status.as_str() {
            "ok" => "no errors detected",
            "unverified" =>
                "no errors detected, but not verified: this drive can conceal errors; check \
                 the tracks with AccurateRip or a rip from a second drive (audio compare)",
            "stopped" => "stopped before the end; nothing was kept",
            _ => "there were errors; see the tracks marked suspicious",
        }
    );
    s
}
