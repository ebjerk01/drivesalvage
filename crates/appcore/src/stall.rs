// SPDX-License-Identifier: GPL-3.0-or-later
//! A drive that stops answering, for an app's status: the process-wide
//! stall of a watched command (`drivesalvage::stall`, the transport's stall
//! watchdog) polled about once a second, and the "Stop waiting" action that
//! asks every watched transport of the process to give up on it. The run
//! then saves what it has and ends (a `drive-stall` event with the outcome
//! `abandoned` in its log). The stop request ends with the stall it was
//! for. docs/STALLS.md.
//!
//! Provenance: original code.

/// The label of the action that stops waiting.
pub const STOP_WAITING: &str = "Stop waiting";
/// The label once it was asked for, until the stall ends.
pub const STOPPING: &str = "Stopping…";
/// What the action does (its accessible description).
pub const STOP_WAITING_HINT: &str =
    "Stop waiting for the drive: the run saves what it has and ends; the command stays with the kernel";

/// What the app shows after a poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StallView {
    /// A watched command is stalled: its message, and whether "Stop
    /// waiting" was already asked for.
    Show { text: String, stopping: bool },
    /// The stall that was shown has ended: hide it.
    Hide,
    /// Nothing to show and nothing shown.
    Idle,
}

impl StallView {
    /// The action's label ("" when none).
    pub fn action(&self) -> &'static str {
        match self {
            StallView::Show {
                stopping: false, ..
            } => STOP_WAITING,
            StallView::Show { stopping: true, .. } => STOPPING,
            _ => "",
        }
    }
}

/// The app's words for a stalled command: what is stalled and for how
/// long, and what the banner's own button does. The command line's
/// message names Ctrl-C; an app names its buttons instead (its stop
/// shortcut is Ctrl+.).
pub fn app_message(n: &drivesalvage_transport::StallNotice) -> String {
    let at = n.lba.map(|l| format!(" at LBA {l}")).unwrap_or_default();
    format!(
        "No answer for {} s ({}{at}; its timeout is {} s). Stop waiting keeps \
         what was read and ends the run, as the job's Stop (Ctrl+.) does. \
         Replugging the drive or its USB bridge usually frees it.",
        n.waited.as_secs(),
        n.command,
        n.timeout.as_secs()
    )
}

/// Follows the process's stall for one window.
#[derive(Debug, Default)]
pub struct StallWatch {
    shown: bool,
}

impl StallWatch {
    pub fn new() -> StallWatch {
        StallWatch::default()
    }

    /// Looks at the process's stall now.
    pub fn poll(&mut self) -> StallView {
        self.update(
            drivesalvage::stall::current().map(|n| app_message(&n)),
            drivesalvage::stall::stop_requested(),
        )
    }

    /// The view for the stall message `current` (None: no stall). When
    /// there is none, a stop request left from the last one is cleared, so
    /// it cannot end the next stall before anyone asked.
    pub fn update(&mut self, current: Option<String>, stopping: bool) -> StallView {
        match current {
            Some(text) => {
                self.shown = true;
                StallView::Show { text, stopping }
            }
            None => {
                drivesalvage::stall::clear_stop();
                if std::mem::take(&mut self.shown) {
                    StallView::Hide
                } else {
                    StallView::Idle
                }
            }
        }
    }

    /// "Stop waiting": every watched command of this process that is past
    /// its timeout stops being waited for (commands within their timeout
    /// are not affected). Does nothing while no stall is shown.
    pub fn stop_waiting(&mut self) -> bool {
        if self.shown {
            drivesalvage::stall::request_stop();
        }
        self.shown
    }

    /// Whether a stall is shown.
    pub fn shown(&self) -> bool {
        self.shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_app_names_its_buttons_not_ctrl_c() {
        let n = drivesalvage_transport::StallNotice {
            phase: drivesalvage_transport::StallPhase::Stalled,
            command: "READ (10)",
            opcode: 0x28,
            lba: Some(1234),
            waited: std::time::Duration::from_secs(95),
            timeout: std::time::Duration::from_secs(30),
        };
        let m = app_message(&n);
        assert!(
            m.contains("95 s") && m.contains("READ (10) at LBA 1234"),
            "{m}"
        );
        assert!(m.contains("Stop waiting") && m.contains("Ctrl+."), "{m}");
        assert!(!m.contains("Ctrl-C"), "{m}");
    }

    // Only the pure transitions: the process-wide stop request is not
    // touched here (other tests of this crate run watched transports).
    #[test]
    fn shows_while_stalled_and_hides_once() {
        let mut w = StallWatch::new();
        assert_eq!(w.update(None, false), StallView::Idle);
        assert!(!w.stop_waiting(), "nothing to stop");
        let v = w.update(Some("drive not answering for 95 s".into()), false);
        assert_eq!(v.action(), STOP_WAITING);
        assert!(w.shown());
        let v = w.update(Some("drive not answering for 96 s".into()), true);
        assert_eq!(
            v,
            StallView::Show {
                text: "drive not answering for 96 s".into(),
                stopping: true
            }
        );
        assert_eq!(v.action(), STOPPING);
        assert_eq!(w.update(None, false), StallView::Hide);
        assert_eq!(w.update(None, false).action(), "");
        assert!(!w.shown());
    }
}
