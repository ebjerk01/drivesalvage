// SPDX-License-Identifier: GPL-3.0-or-later
//! The window's view of every page's job: which jobs run now (the close
//! guard and Ctrl+Q ask first while one does), and a desktop notification
//! when one ends (Settings, "notify when a job ends"). Also the window's
//! shortcuts beyond the pages': Ctrl+1…9 open the first nine pages (in the
//! 1.0.0-rc2 order), Ctrl+, opens Settings, Ctrl+O opens an image, Ctrl+?
//! lists the shortcuts, F10 the main menu, Ctrl+Q quits.
//!
//! Provenance: original code. Notifications go through
//! `drivesalvage-notify` (freedesktop Desktop Notifications over D-Bus),
//! the alert path the rest of the suite uses.
#![forbid(unsafe_code)]

use slint::ComponentHandle;

use super::kit_b::go;
use crate::app::{App, DialogAction};
use crate::backup::Tone;
use crate::ui::{AppState, ImagesState};

/// The pages Ctrl+1 … Ctrl+9 open: the first nine, in the 1.0.0-rc2 order.
pub const KEY_PAGES: [&str; 9] = [
    "backup", "audio", "library", "rescue", "files", "diagnose", "images", "salvage", "create",
];

/// The shortcut hint of a sidebar row.
pub fn key_hint(id: &str) -> String {
    if id == "settings" {
        return "^,".into();
    }
    KEY_PAGES
        .iter()
        .position(|p| *p == id)
        .map(|i| format!("^{}", i + 1))
        .unwrap_or_default()
}

/// The page title of an id (the sidebar's).
pub fn title(id: &str) -> &'static str {
    match id {
        "library-check" => "Library check",
        "backup-save" => "Save damaged files",
        "files-volume" => "Copy out a ZFS volume",
        _ => crate::app::PAGES
            .iter()
            .find(|p| p.0 == id)
            .map_or("A job", |p| p.1),
    }
}

/// The phase of a page's job, by its name: finished or stopped, and the
/// error when it stopped. Every page's `Phase` has `Done`/`Problems` for
/// a finished job and `Stopped`/`Failed` for one that did not finish.
fn end_of(phase: &impl std::fmt::Debug, error: &Option<String>) -> (bool, String) {
    let p = format!("{phase:?}");
    let ok = !matches!(p.as_str(), "Stopped" | "Failed");
    let summary = match (ok, error) {
        (false, Some(e)) => drivesalvage_appcore::human::error(e),
        (true, _) if p == "Problems" || p == "Damaged" => {
            "Finished with problems: see the page".into()
        }
        _ => String::new(),
    };
    (ok, summary)
}

/// The jobs running now, by page id.
pub fn running(app: &App) -> Vec<&'static str> {
    let p = &app.pages;
    let mut v = Vec::new();
    let mut add = |id: &'static str, busy: bool| {
        if busy {
            v.push(id);
        }
    };
    add("backup", app.backup.borrow().phase.busy());
    add("backup-save", p.backup_x.saving.get());
    add("audio", p.audio.state.borrow().busy());
    add("library", p.library.state.borrow().busy());
    add("library-check", p.library.state.borrow().checking);
    add("rescue", p.rescue.state.borrow().busy());
    add("files", p.files.state.borrow().busy());
    add("files-volume", p.files.copying_volume.get());
    add(
        "images",
        matches!(
            p.images.state.borrow().phase,
            crate::images::Phase::Working | crate::images::Phase::Stopping
        ),
    );
    add("salvage", p.salvage.state.borrow().busy());
    add("create", p.create.state.borrow().busy());
    add("burn", p.burn.state.borrow().busy());
    add("ecc", p.ecc.state.borrow().busy());
    add("tape", p.tape.state.borrow().busy());
    add("fbackup", p.fbackup.state.borrow().busy());
    {
        let a = p.archives.state.borrow();
        add("archives", a.tape.phase.busy() || a.arch.phase.busy());
    }
    v
}

/// Which other page's job holds an optical drive, as the sidebar says it
/// ("Library · reading"); Disc backup's own job shows on its drive card.
pub fn drive_owner(app: &App, node: &std::path::Path) -> Option<String> {
    let p = &app.pages;
    {
        let a = p.audio.state.borrow();
        if a.busy() && a.device().is_some_and(|d| d.node == node) {
            return Some("Audio CD · ripping".into());
        }
    }
    {
        let l = p.library.state.borrow();
        if l.busy()
            && l.drives
                .iter()
                .zip(&l.use_drive)
                .any(|(d, u)| *u && d.node == node)
        {
            return Some("Library · reading".into());
        }
    }
    {
        let b = p.burn.state.borrow();
        if b.busy() && b.current_target().is_some_and(|t| t.node == node) {
            return Some("Burn · writing".into());
        }
    }
    None
}

/// The pages whose jobs read a drive through the stall watch, and show a
/// stall in their own status panel.
pub const STALL_PAGES: [&str; 4] = ["backup", "audio", "library", "rescue"];

/// The page whose job waits for a stalled drive: the first running job of
/// a page that reads drives ("" when none runs, e.g. a probe).
pub fn stall_page(app: &App) -> &'static str {
    let now = running(app);
    STALL_PAGES
        .iter()
        .copied()
        .find(|p| now.contains(p))
        .or_else(|| now.first().copied())
        .unwrap_or("")
}

/// How the job of page `id` ended: finished (true) or stopped, and a line.
fn ended(app: &App, id: &str) -> (bool, String) {
    let p = &app.pages;
    match id {
        "backup" => {
            let b = app.backup.borrow();
            match (&b.outcome, &b.error) {
                (Some(o), _) => (true, o.verdict.clone()),
                (None, Some(e)) => (false, drivesalvage_appcore::human::error(e)),
                _ => (b.phase.finished(), String::new()),
            }
        }
        "audio" => {
            let s = p.audio.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "library" => {
            let s = p.library.state.borrow();
            let (ok, mut sum) = end_of(&s.phase, &s.error);
            if ok {
                if let Some(r) = &s.result {
                    sum = r.clone();
                }
            }
            (ok, sum)
        }
        "rescue" => {
            let s = p.rescue.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "files" => {
            let s = p.files.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "images" => {
            let s = p.images.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "salvage" => {
            let s = p.salvage.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "create" => {
            let s = p.create.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "burn" => {
            let s = p.burn.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "ecc" => {
            let s = p.ecc.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "tape" => {
            let s = p.tape.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "fbackup" => {
            let s = p.fbackup.state.borrow();
            end_of(&s.phase, &s.error)
        }
        "archives" => p.archives.state.borrow().job_end(),
        _ => (true, String::new()),
    }
}

/// Compare the running jobs with the last look: a job that is no longer
/// running has ended, and gets its notification. Called before and after
/// the UI thread handles the workers' messages.
pub fn watch(app: &App) {
    let now = running(app);
    let before = app.jobs_seen.replace(now.clone());
    if before != now {
        // The sidebar's drive rows say which job holds a drive.
        app.render();
    }
    for id in before.into_iter().filter(|id| !now.contains(id)) {
        let (ok, summary) = ended(app, id);
        job_finished(app, title(id), &summary, ok);
    }
}

/// A job ended: a desktop notification when Settings allow it. The
/// notifications of this app are kept in `App::notified` too (tests); only
/// the desktop app sends them.
pub fn job_finished(app: &App, title: &str, summary: &str, ok: bool) {
    if !app.settings.borrow().notify {
        return;
    }
    let head = drivesalvage_appcore::task::end_heading(title, ok);
    app.notified
        .borrow_mut()
        .push((head.clone(), summary.to_owned()));
    if !app.opts.desktop {
        return;
    }
    let alert = drivesalvage_notify::Alert::new(
        drivesalvage_notify::event::Event::BatchCompleted,
        head,
        summary,
    );
    // D-Bus on a thread of its own: a desktop without a notification
    // service never holds up the window (the call gives up after 15 s).
    let _ = std::thread::Builder::new()
        .name("ds-gui-notify".into())
        .spawn(move || {
            let _ = drivesalvage_notify::desktop::send(&alert, None);
        });
}

/// Ctrl+Q, the main menu's Quit or the window's close button: close, or,
/// while a job runs, say so and keep the window (a half-done job is
/// cancelled on its page first). Returns whether the
/// window may close.
pub fn may_close(app: &App) -> bool {
    let jobs = running(app);
    let Some(first) = jobs.first().copied() else {
        return true;
    };
    let names: Vec<&str> = jobs.iter().map(|id| title(id)).collect();
    let what = match names.as_slice() {
        [one] => format!("{one} is still running."),
        many => format!("These jobs are still running: {}.", many.join(", ")),
    };
    let page = match first {
        "library-check" => "library",
        "backup-save" => "backup",
        "files-volume" => "files",
        p => p,
    };
    app.show_dialog(
        DialogAction::ShowPage(page),
        "A job is still running",
        &format!(
            "{what} Stop it on its page and wait until it has stopped, then close. \
             Reads that were stopped can be resumed later."
        ),
        Tone::Warn,
        "Show the job",
        "Keep running",
        false,
    );
    false
}

/// Ctrl+Q and the menu's Quit: close the window unless a job runs.
pub fn quit(app: &App) {
    if may_close(app) {
        app.with_ui(|ui| {
            let _ = ui.hide();
        });
    }
}

/// Ctrl+O: the Images page and its chooser ("Open an image").
pub fn open_image(app: &App) {
    go(app, "images");
    app.with_ui(|ui| ui.global::<ImagesState>().invoke_open_image());
}

/// The main menu's entries (F10): id and title.
pub const MENU: [(&str, &str); 4] = [
    ("settings", "Settings"),
    ("shortcuts", "Keyboard shortcuts"),
    ("about", "About drivesalvage"),
    ("quit", "Quit"),
];

/// A main menu entry was chosen.
pub fn menu(app: &App, id: &str) {
    app.with_ui(|ui| ui.global::<AppState>().set_menu_shown(false));
    match id {
        "settings" | "about" => go(app, id),
        "shortcuts" => app.with_ui(|ui| ui.global::<AppState>().set_shortcuts_shown(true)),
        "quit" => quit(app),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_open_the_first_nine_pages() {
        assert_eq!(key_hint("backup"), "^1");
        assert_eq!(key_hint("rescue"), "^4");
        assert_eq!(key_hint("create"), "^9");
        assert_eq!(key_hint("fbackup"), "");
        assert_eq!(key_hint("settings"), "^,");
        for id in KEY_PAGES {
            assert!(crate::app::PAGES.iter().any(|p| p.0 == id), "{id}");
        }
    }

    #[test]
    fn ends_read_from_the_phase() {
        #[derive(Debug)]
        enum P {
            Done,
            Problems,
            Stopped,
            Failed,
        }
        assert_eq!(end_of(&P::Done, &None), (true, String::new()));
        assert!(end_of(&P::Problems, &None).0);
        assert!(!end_of(&P::Stopped, &None).0);
        let (ok, s) = end_of(&P::Failed, &Some("disk full".into()));
        assert!(!ok);
        assert!(!s.is_empty());
        assert_eq!(title("backup"), "Disc backup");
        assert_eq!(title("library-check"), "Library check");
    }
}
