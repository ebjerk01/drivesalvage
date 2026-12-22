// SPDX-License-Identifier: GPL-3.0-or-later
//! Human wording: sizes, durations and error messages that say what to do.
//!
//! Provenance: original code.

/// "1.5 GB" (decimal units, as disk makers label them).
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["bytes", "kB", "MB", "GB", "TB", "PB"];
    if n < 1000 {
        return format!("{n} bytes");
    }
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

/// "1 h 02 min", "3 min 05 s", "12 s".
pub fn duration(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "unknown".into();
    }
    let s = secs.round() as u64;
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min {:02} s", s / 60, s % 60),
        _ => format!("{} h {:02} min", s / 3600, (s % 3600) / 60),
    }
}

/// An error from the engine or the system, with a hint at what to do. The
/// original text is kept (after the hint) so nothing is lost.
pub fn error(e: &str) -> String {
    let e = e.trim();
    if e.contains("\n\nDetails: ") {
        return e.to_owned();
    }
    let lower = e.to_ascii_lowercase();
    let hint = if lower.contains("permission denied") || lower.contains("operation not permitted") {
        Some(
            "No permission to use this device. Optical drives need the cdrom group; \
             disks and SMART data need root (or the disk group).",
        )
    } else if lower.contains("no medium") || lower.contains("medium not present") {
        Some("There is no disc in the drive. Insert one and wait a moment.")
    } else if lower.contains("no such file") || lower.contains("not found") {
        Some("The file or device is gone. It may have been unplugged or moved.")
    } else if lower.contains("no space left") {
        Some("The destination is full. Free some space or choose another folder.")
    } else if lower.contains("read-only file system") {
        Some("The destination is read-only. Choose another folder.")
    } else if lower.contains("file exists") || lower.contains("already exists") {
        Some("The output already exists. Choose another name or folder; nothing was overwritten.")
    } else if lower.contains("device or resource busy") {
        Some("The device is in use by another program. Close it and try again.")
    } else if lower.starts_with("cancelled") {
        return e.to_owned();
    } else if lower.starts_with("refused") {
        Some("A safety check stopped this before anything was read.")
    } else {
        None
    };
    match hint {
        Some(h) if !e.is_empty() => format!("{h}\n\nDetails: {e}"),
        Some(h) => h.to_owned(),
        None if e.is_empty() => "Unknown error; see the work log.".into(),
        None => e.to_owned(),
    }
}

/// The text with its first letter in upper case (ASCII).
pub fn capitalised(s: &str) -> String {
    let mut s = s.to_owned();
    if let Some(f) = s.get_mut(0..1) {
        f.make_ascii_uppercase();
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_times() {
        assert_eq!(bytes(512), "512 bytes");
        assert_eq!(bytes(1_000_204_886_016), "1.0 TB");
        assert_eq!(bytes(4_700_000_000), "4.7 GB");
        assert_eq!(duration(5.2), "5 s");
        assert_eq!(duration(185.0), "3 min 05 s");
        assert_eq!(duration(3725.0), "1 h 02 min");
        assert_eq!(duration(f64::NAN), "unknown");
    }

    #[test]
    fn errors_get_hints() {
        let e = error("cannot open /dev/sdb read-only: Permission denied (os error 13)");
        assert!(e.starts_with("No permission"));
        assert!(e.ends_with("(os error 13)"));
        assert_eq!(error("Cancelled; project kept"), "Cancelled; project kept");
        assert_eq!(error("odd failure"), "odd failure");
        assert!(error("").contains("work log"));
    }

    #[test]
    fn capitalised_first_letter() {
        assert_eq!(capitalised("stopped"), "Stopped");
        assert_eq!(capitalised(""), "");
        assert_eq!(capitalised("éa"), "éa");
    }
}
