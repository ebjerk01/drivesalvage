// SPDX-License-Identifier: GPL-3.0-or-later
//! The one status vocabulary of the app: every page's badge, status light
//! and summary line says one of these words, in its tone. The pages decide
//! which applies through the functions here (pure, unit-tested), never in
//! their `.slint` files.
//!
//! - **Needs input** (neutral): something the user must choose is missing.
//! - **Blocked** (warn): the system refuses (no access, no camera, a module
//!   or helper missing, writing turned off).
//! - **Ready** (accent): only while the page's main button is enabled.
//! - **Working** / **Stopping** (accent).
//! - **Complete** (good): the job finished and nothing is lost.
//! - **Finished with damage** (warn): the job finished and something is
//!   lost (unreadable sectors, damaged files, a failed check).
//! - **Stopped** (warn): stopped before the end; what was done is kept,
//!   the rest is missing.
//! - **Failed** (bad): the job could not do its work.
//! - **Preview** (neutral): a dry run; nothing was changed. Never "done".
//!
//! docs/GUI.md, "One status vocabulary".
//!
//! Provenance: original code.
#![forbid(unsafe_code)]

use crate::backup::Tone;

/// A page's (or a job's) state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    NeedsInput,
    Blocked,
    Ready,
    Working,
    Stopping,
    Complete,
    Damaged,
    Stopped,
    Failed,
    Preview,
}

impl Status {
    pub const ALL: [Status; 10] = [
        Status::NeedsInput,
        Status::Blocked,
        Status::Ready,
        Status::Working,
        Status::Stopping,
        Status::Complete,
        Status::Damaged,
        Status::Stopped,
        Status::Failed,
        Status::Preview,
    ];

    /// The badge's word (capitals, short).
    pub fn word(self) -> &'static str {
        match self {
            Status::NeedsInput => "NEEDS INPUT",
            Status::Blocked => "BLOCKED",
            Status::Ready => "READY",
            Status::Working => "WORKING",
            Status::Stopping => "STOPPING",
            Status::Complete => "COMPLETE",
            Status::Damaged => "DAMAGED",
            Status::Stopped => "STOPPED",
            Status::Failed => "FAILED",
            Status::Preview => "PREVIEW",
        }
    }

    /// The state in a sentence ("Finished with damage").
    pub fn label(self) -> &'static str {
        match self {
            Status::NeedsInput => "Needs input",
            Status::Blocked => "Blocked",
            Status::Ready => "Ready",
            Status::Working => "Working",
            Status::Stopping => "Stopping",
            Status::Complete => "Complete",
            Status::Damaged => "Finished with damage",
            Status::Stopped => "Stopped",
            Status::Failed => "Failed",
            Status::Preview => "Preview",
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Status::NeedsInput | Status::Preview => Tone::Neutral,
            Status::Blocked | Status::Damaged | Status::Stopped => Tone::Warn,
            Status::Ready | Status::Working | Status::Stopping => Tone::Accent,
            Status::Complete => Tone::Good,
            Status::Failed => Tone::Bad,
        }
    }

    /// (word, tone): what the pages' `word()` return.
    pub fn pair(self) -> (&'static str, Tone) {
        (self.word(), self.tone())
    }

    pub fn busy(self) -> bool {
        matches!(self, Status::Working | Status::Stopping)
    }

    /// A job's end: what it lost decides between complete and damaged.
    pub fn finished(lost: bool) -> Status {
        if lost {
            Status::Damaged
        } else {
            Status::Complete
        }
    }

    /// A page with no job running: blocked by the system, waiting for the
    /// user, or ready (only when the main action can start).
    pub fn idle(blocked: bool, can_start: bool) -> Status {
        if blocked {
            Status::Blocked
        } else if can_start {
            Status::Ready
        } else {
            Status::NeedsInput
        }
    }
}

/// The tone of an outcome's summary line: by what it lost, not by the fact
/// that the job ended.
pub fn outcome_tone(lost: bool) -> Tone {
    Status::finished(lost).tone()
}

/// The tone of a page's status line: once a job ended (or is stopping) the
/// line takes the tone of the page's state, so a line never says "good"
/// next to a damaged badge; before and while working, the page's own tone.
pub fn line_tone(status: Status, line: Tone) -> Tone {
    match status {
        Status::Complete
        | Status::Damaged
        | Status::Stopped
        | Status::Failed
        | Status::Preview
        | Status::Stopping => status.tone(),
        _ => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_state_has_its_own_word_and_label() {
        let mut words: Vec<_> = Status::ALL.iter().map(|s| s.word()).collect();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), Status::ALL.len());
        for s in Status::ALL {
            assert_eq!(s.word(), s.word().to_uppercase());
            assert!(s.word().len() <= 12, "{s:?}: badges stay short");
            assert!(!s.label().is_empty());
        }
    }

    #[test]
    fn damage_is_never_good_and_ready_needs_the_button() {
        assert_eq!(Status::finished(true).tone(), Tone::Warn);
        assert_eq!(Status::finished(false).tone(), Tone::Good);
        assert_eq!(
            Status::Preview.tone(),
            Tone::Neutral,
            "a dry run is not done"
        );
        assert_eq!(Status::idle(false, false), Status::NeedsInput);
        assert_eq!(Status::idle(false, true), Status::Ready);
        // Blocked wins over a button the page would otherwise enable.
        assert_eq!(Status::idle(true, true), Status::Blocked);
        assert_eq!(Status::Blocked.tone(), Tone::Warn);
        assert_eq!(line_tone(Status::Damaged, Tone::Good), Tone::Warn);
        assert_eq!(line_tone(Status::Preview, Tone::Good), Tone::Neutral);
        assert_eq!(line_tone(Status::NeedsInput, Tone::Bad), Tone::Bad);
        // Only Complete is good.
        for s in Status::ALL {
            assert_eq!(s.tone() == Tone::Good, s == Status::Complete, "{s:?}");
        }
    }
}
