// SPDX-License-Identifier: GPL-3.0-or-later
//! File backup glue: [`crate::fbackup::Fbackup`] to `FbackupState`; the
//! backup jobs, restores, checks and prunes on worker threads.
//!
//! Provenance: original code over the Slint Rust API.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use drivesalvage_appcore::filebackup as fb;
use slint::{ComponentHandle, ModelRc, VecModel};

use super::kit_b::{self, choose, Pick};
use super::{background, list_row, open_path, rows_in, ss, stats, tone, window};
use crate::app::{update_model, App};
use crate::backend::pages_c::JobEvent;
use crate::backup::Notice;
use crate::fbackup::{health_badge, Listing, Op, Outcome, Phase, Request, Save};
use crate::human::plural;
use crate::ui::{AppWindow, FbackupState, ListRow, PagePhase};

/// The page's dialogs use ids 110 to 119 ([`answer`]): stop the job?
pub const ASK_STOP: u32 = 110;
/// Prune for real (after a dry run)?
pub const ASK_PRUNE: u32 = 111;
/// Delete the job (never its repository)?
pub const ASK_DELETE: u32 = 112;

#[derive(Default)]
pub struct View {
    pub state: RefCell<crate::fbackup::Fbackup>,
    jobs: Rc<VecModel<ListRow>>,
    snaps: Rc<VecModel<ListRow>>,
    results: Rc<VecModel<ListRow>>,
    decisions: Rc<VecModel<ListRow>>,
    entries: Rc<VecModel<ListRow>>,
    win_entries: Cell<(usize, usize)>,
    win_jobs: Cell<(usize, usize)>,
    win_snaps: Cell<(usize, usize)>,
    win_results: Cell<(usize, usize)>,
    win_decisions: Cell<(usize, usize)>,
    stop: RefCell<Option<Arc<AtomicBool>>>,
    asked: Cell<bool>,
}

fn with(app: &Rc<App>, f: fn(&App)) -> impl Fn() + 'static {
    let w = Rc::downgrade(app);
    move || {
        if let Some(app) = w.upgrade() {
            f(&app)
        }
    }
}

fn with_b(app: &Rc<App>, f: fn(&App, bool)) -> impl Fn(bool) + 'static {
    let w = Rc::downgrade(app);
    move |v| {
        if let Some(app) = w.upgrade() {
            f(&app, v)
        }
    }
}

fn with_i(app: &Rc<App>, f: fn(&App, usize)) -> impl Fn(i32) + 'static {
    let w = Rc::downgrade(app);
    move |i| {
        if let Some(app) = w.upgrade() {
            f(&app, i.max(0) as usize)
        }
    }
}

fn with_win(
    app: &Rc<App>,
    cell: fn(&View) -> &Cell<(usize, usize)>,
) -> impl Fn(i32, i32) + 'static {
    let w = Rc::downgrade(app);
    move |f, c| {
        if let Some(app) = w.upgrade() {
            cell(&app.pages.fbackup).set(window(f, c));
            render_rows(&app);
        }
    }
}

pub fn install(app: &Rc<App>, ui: &AppWindow) {
    let s = ui.global::<FbackupState>();
    let v = &app.pages.fbackup;
    s.set_jobs(ModelRc::from(v.jobs.clone()));
    s.set_snapshots(ModelRc::from(v.snaps.clone()));
    s.set_results(ModelRc::from(v.results.clone()));
    s.set_decisions(ModelRc::from(v.decisions.clone()));
    s.set_entries(ModelRc::from(v.entries.clone()));
    s.on_entries_window(with_win(app, |v| &v.win_entries));
    s.on_open_browser(with(app, |app| {
        let l = app.pages.fbackup.state.borrow_mut().open_browser();
        list(app, l);
    }));
    s.on_close_browser(with(app, |app| {
        app.pages.fbackup.state.borrow_mut().close_browser();
        render(app);
    }));
    s.on_browse_up(with(app, |app| {
        let l = app.pages.fbackup.state.borrow_mut().up();
        list(app, l);
    }));
    s.on_select_entry(with_i(app, |app, i| {
        app.pages.fbackup.state.borrow_mut().select_entry(i);
        render(app);
    }));
    s.on_enter_entry(with_i(app, enter_entry));
    s.on_open_edit(with(app, |app| {
        app.pages.fbackup.state.borrow_mut().open_edit();
        render(app);
    }));
    let w = Rc::downgrade(app);
    s.on_set_new_exclude(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.fbackup.state.borrow_mut().set_new_exclude(&t);
            render(&app);
        }
    });
    s.on_save_keep(with(app, save_keep));
    s.on_delete_job(with(app, ask_delete));
    s.on_jobs_window(with_win(app, |v| &v.win_jobs));
    s.on_snapshots_window(with_win(app, |v| &v.win_snaps));
    s.on_results_window(with_win(app, |v| &v.win_results));
    s.on_decisions_window(with_win(app, |v| &v.win_decisions));
    s.on_select_job(with_i(app, select_job));
    s.on_select_snapshot(with_i(app, |app, i| {
        app.pages.fbackup.state.borrow_mut().select_snapshot(i);
        render(app);
    }));
    s.on_run(with(app, start));
    s.on_stop(with(app, ask_stop));
    s.on_refresh(with(app, refresh));
    s.on_set_schedule(with_b(app, set_schedule));
    s.on_choose_target(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose a new or empty folder to restore into",
            None,
            |app, p| set_target(app, p[0].clone()),
        )
    }));
    s.on_restore(with(app, |app| run(app, Op::Restore)));
    s.on_open_target(with(app, |app| {
        let p = match &app.pages.fbackup.state.borrow().outcome {
            Some(Outcome::Restored(r)) => Some(r.target.clone()),
            _ => None,
        };
        if let Some(p) = p {
            open_path(app, &p);
        }
    }));
    s.on_set_full(with_b(app, |app, v| {
        app.pages.fbackup.state.borrow_mut().full = v;
        render(app);
    }));
    s.on_set_repair(with_b(app, |app, v| {
        app.pages.fbackup.state.borrow_mut().repair = v;
        render(app);
    }));
    s.on_check(with(app, |app| run(app, Op::Check)));
    let w = Rc::downgrade(app);
    s.on_set_keep(move |i, v| {
        if let Some(app) = w.upgrade() {
            app.pages
                .fbackup
                .state
                .borrow_mut()
                .set_keep(i.max(0) as usize, v.max(0) as u32);
            render(&app);
        }
    });
    s.on_dry_run(with(app, |app| run(app, Op::DryRun)));
    s.on_prune(with(app, ask_prune));
    s.on_open_new(with_b(app, |app, v| {
        app.pages.fbackup.state.borrow_mut().open_new(v);
        render(app);
    }));
    let w = Rc::downgrade(app);
    s.on_set_new_name(move |t| {
        if let Some(app) = w.upgrade() {
            app.pages.fbackup.state.borrow_mut().set_new_name(&t);
            render(&app);
        }
    });
    s.on_choose_new_repo(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose the repository: an existing one, or a new or empty folder on the backup disk",
            None,
            |app, p| set_new_repo(app, p[0].clone()),
        )
    }));
    s.on_add_new_paths(with(app, |app| {
        choose(
            app,
            Pick::Folder,
            "Choose a folder to back up",
            None,
            add_new_paths,
        )
    }));
    s.on_clear_new_paths(with(app, |app| {
        app.pages.fbackup.state.borrow_mut().clear_new_paths();
        render(app);
    }));
    s.on_add_job(with(app, add_job));
    render(app);
}

/// The page was opened: read the jobs (once; F5 reads them again).
pub fn shown(app: &App) {
    if app.pages.fbackup.asked.replace(true) {
        load_snapshots(app);
        return;
    }
    refresh(app);
}

/// F5: read the jobs (and the selected job's snapshots) again.
pub fn refresh(app: &App) {
    {
        let mut st = app.pages.fbackup.state.borrow_mut();
        if st.loading {
            return;
        }
        st.loading = true;
        // The snapshots are read again too.
        if !st.snaps_loading {
            st.snaps_of = None;
        }
    }
    app.pages.fbackup.asked.set(true);
    let b = app.backend.clone();
    background(
        app,
        "fbackup-jobs",
        move || b.fb_jobs(),
        |app, rows| {
            app.pages.fbackup.state.borrow_mut().set_jobs(rows);
            load_snapshots(app);
            render(app);
        },
    );
    render(app);
}

/// Read the selected job's snapshots if they are not read yet.
fn load_snapshots(app: &App) {
    let Some((repo, job)) = app.pages.fbackup.state.borrow_mut().want_snapshots() else {
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "fbackup-snapshots",
        move || {
            let r = b.fb_snapshots(&repo, &job);
            (job, r)
        },
        |app, (job, r)| {
            app.pages.fbackup.state.borrow_mut().set_snapshots(&job, r);
            // Another job may have been selected meanwhile.
            load_snapshots(app);
            render(app);
        },
    );
    render(app);
}

/// Select job `i` of the list.
pub fn select_job(app: &App, i: usize) {
    app.pages.fbackup.state.borrow_mut().select(i);
    load_snapshots(app);
    render(app);
}

/// Restore into `p`: refused when it is a file or a folder with something
/// in it.
pub fn set_target(app: &App, p: PathBuf) {
    let problem = fb::restore_target_problem(&p);
    app.pages.fbackup.state.borrow_mut().set_target(p, problem);
    render(app);
}

/// Read a folder of the open snapshot.
fn list(app: &App, l: Option<Listing>) {
    let Some((repo, id, path)) = l else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "fbackup-ls",
        move || {
            let r = b.fb_ls(&repo, &id, &path);
            (id, path, r)
        },
        |app, (id, path, r)| {
            app.pages
                .fbackup
                .state
                .borrow_mut()
                .set_listing(&id, &path, r);
            app.pages.fbackup.win_entries.set((0, 0));
            render(app);
        },
    );
    render(app);
}

/// Return on a browser row: open a folder (a file is chosen).
pub fn enter_entry(app: &App, i: usize) {
    let l = {
        let mut st = app.pages.fbackup.state.borrow_mut();
        st.select_entry(i);
        st.enter(i)
    };
    if l.is_some() {
        list(app, l);
    } else {
        render(app);
    }
}

/// Show the page's last job change as a toast.
fn notice(app: &App) {
    let n = app.pages.fbackup.state.borrow_mut().notice.take();
    if let Some((text, tone)) = n {
        app.toast(&Notice { text, tone });
    }
}

/// Store the rules on the Retention tab with the selected job.
pub fn save_keep(app: &App) {
    let Some((job, keep)) = app.pages.fbackup.state.borrow_mut().start_save_keep() else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "fbackup-keep",
        move || {
            let r = b.fb_set_keep(&job, keep);
            (job, r)
        },
        |app, (job, r)| {
            app.pages.fbackup.state.borrow_mut().keep_saved(&job, r);
            notice(app);
            render(app);
        },
    );
    render(app);
}

/// Delete: asks first, and says the repository is kept.
pub fn ask_delete(app: &App) {
    let Some((job, repo)) = app.pages.fbackup.state.borrow().delete_question() else {
        render(app);
        return;
    };
    app.show_dialog(
        crate::app::DialogAction::Page(ASK_DELETE),
        &format!("Delete the job '{job}'?"),
        &format!(
            "The job's settings, its status and its schedule are removed. The repository {repo} and every snapshot in it are NOT deleted: they stay on the backup disk and can still be restored (add a job with the same repository, or use `drivesalvage backup`). Delete that folder yourself if you no longer need it."
        ),
        crate::backup::Tone::Warn,
        "Delete job",
        "Keep the job",
        crate::app::Ask::Careful,
    );
}

fn delete(app: &App) {
    let Some(job) = app.pages.fbackup.state.borrow_mut().start_delete() else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "fbackup-delete",
        move || b.fb_delete_job(&job),
        |app, r| {
            app.pages.fbackup.state.borrow_mut().deleted(r);
            notice(app);
            load_snapshots(app);
            render(app);
        },
    );
    render(app);
}

/// The new job's repository.
pub fn set_new_repo(app: &App, p: PathBuf) {
    app.pages.fbackup.state.borrow_mut().set_new_repo(p);
    render(app);
}

/// Folders for the new job to back up.
pub fn add_new_paths(app: &App, v: Vec<PathBuf>) {
    app.pages.fbackup.state.borrow_mut().add_new_paths(v);
    render(app);
}

fn add_job(app: &App) {
    let Some(n) = app.pages.fbackup.state.borrow_mut().start_add() else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "fbackup-add",
        move || match n {
            Save::New(n) => b.fb_add_job(&n),
            Save::Edit(f) => b.fb_edit_job(&f),
        },
        |app, r| {
            app.pages.fbackup.state.borrow_mut().added(r);
            notice(app);
            load_snapshots(app);
            render(app);
        },
    );
    render(app);
}

fn set_schedule(app: &App, on: bool) {
    let Some((job, on)) = app.pages.fbackup.state.borrow_mut().start_schedule(on) else {
        render(app);
        return;
    };
    let b = app.backend.clone();
    background(
        app,
        "fbackup-schedule",
        move || {
            let r = b.fb_schedule(&job, on);
            (job, r)
        },
        |app, (job, r)| {
            app.pages.fbackup.state.borrow_mut().schedule_done(&job, r);
            render(app);
        },
    );
    render(app);
}

/// Ctrl+Return or Run now: back up the selected job.
pub fn start(app: &App) {
    run(app, Op::Run);
}

fn run(app: &App, op: Op) {
    let Some(req) = app.pages.fbackup.state.borrow_mut().start(op) else {
        render(app);
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    *app.pages.fbackup.stop.borrow_mut() = Some(stop.clone());
    let b = app.backend.clone();
    kit_b::run_job(
        app,
        "fbackup",
        move |ev| match req {
            Request::Run { job } => b.fb_run(&job, &stop, ev).map(Outcome::Ran),
            Request::Restore {
                repo,
                snapshot,
                paths,
                target,
            } => b
                .fb_restore(&repo, &snapshot, &paths, &target, &stop, ev)
                .map(Outcome::Restored),
            Request::Check { repo, full, repair } => b
                .fb_check(&repo, full, repair, &stop, ev)
                .map(Outcome::Checked),
            Request::Prune {
                repo,
                job,
                policy,
                dry_run,
            } => b
                .fb_prune(&repo, &job, policy, dry_run, &stop, ev)
                .map(Outcome::Pruned),
        },
        events,
        |app, r| {
            app.pages.fbackup.stop.borrow_mut().take();
            let reload = app.pages.fbackup.state.borrow_mut().finish(r);
            if reload {
                refresh(app);
            } else {
                load_snapshots(app);
            }
            render(app);
        },
    );
    render(app);
}

fn events(app: &App, v: Vec<JobEvent>) {
    {
        let mut st = app.pages.fbackup.state.borrow_mut();
        for e in v {
            st.event(e);
        }
    }
    render(app);
}

/// Ctrl+. or Stop: ask first.
pub fn ask_stop(app: &App) {
    let st = app.pages.fbackup.state.borrow();
    if st.phase != Phase::Working {
        return;
    }
    let (title, body, confirm) = match st.op {
        Some(Op::Run) => (
            "Stop the backup?",
            "No snapshot is written for this run. What was stored so far stays in the repository and is reused next time.",
            "Stop backup",
        ),
        Some(Op::Restore) => (
            "Stop the restore?",
            "The files restored so far stay in the folder; the rest are not restored.",
            "Stop restore",
        ),
        Some(Op::Check) => (
            "Stop the check?",
            "What was checked so far is not reported. Nothing in the repository is changed by stopping.",
            "Stop check",
        ),
        _ => (
            "Stop retention?",
            "Snapshots removed so far stay removed; the rest stay.",
            "Stop",
        ),
    };
    drop(st);
    super::ask(app, ASK_STOP, title, body, confirm, false);
}

/// The answer to [`ask_stop`].
pub fn stop(app: &App) {
    if app.pages.fbackup.state.borrow_mut().stop() {
        if let Some(s) = app.pages.fbackup.stop.borrow().as_ref() {
            s.store(true, Ordering::Relaxed);
        }
    }
    render(app);
}

/// Prune: only after a current dry run, and only once confirmed.
pub fn ask_prune(app: &App) {
    let st = app.pages.fbackup.state.borrow();
    if st.blocker(Op::Prune).is_some() {
        drop(st);
        render(app);
        return;
    }
    let Some(p) = st.current_plan() else {
        return;
    };
    let job = st.selected().map(|j| j.name.clone()).unwrap_or_default();
    let body = format!(
        "The dry run marked {} of '{job}' for removal and keeps {}. Removed snapshots cannot be restored any more; data no snapshot uses is deleted from the repository.",
        plural(p.removed, "snapshot", "snapshots"),
        p.kept
    );
    let title = format!("Remove {}?", plural(p.removed, "snapshot", "snapshots"));
    drop(st);
    super::ask(app, ASK_PRUNE, &title, &body, "Remove snapshots", true);
}

/// A dialog of this page (id 110 to 119) was confirmed.
pub fn answer(app: &App, id: u32) {
    match id {
        ASK_STOP => stop(app),
        ASK_PRUNE => run(app, Op::Prune),
        ASK_DELETE => delete(app),
        _ => {}
    }
}

fn render_rows(app: &App) {
    let v = &app.pages.fbackup;
    let st = v.state.borrow();
    let row =
        |i: usize, r: Option<(String, String, String, crate::backup::Tone, String)>, active| {
            r.map(|(t, sub, meta, tn, badge)| list_row(i, &t, &sub, &meta, tn, &badge, tn, active))
        };
    let running = st.busy() && st.op == Some(Op::Run);
    let jobs = rows_in(v.win_jobs.get(), st.jobs.len(), |i| {
        row(i, st.job_row(i), running && i == st.current)
    });
    let snaps = rows_in(v.win_snaps.get(), st.snaps.len(), |i| {
        row(i, st.snap_row(i), false)
    });
    let res = st.result_rows();
    let results = rows_in(v.win_results.get(), res.len(), |i| {
        row(i, res.get(i).cloned(), false)
    });
    let decisions = rows_in(v.win_decisions.get(), st.decisions().len(), |i| {
        row(i, st.decision_row(i), false)
    });
    let n_entries = st.browser.as_ref().map_or(0, |b| b.entries.len());
    let entries = rows_in(v.win_entries.get(), n_entries, |i| {
        row(i, st.entry_row(i), false)
    });
    drop(st);
    update_model(&v.jobs, jobs);
    update_model(&v.snaps, snaps);
    update_model(&v.results, results);
    update_model(&v.decisions, decisions);
    update_model(&v.entries, entries);
}

pub fn render(app: &App) {
    let Some(ui) = app.ui() else {
        return;
    };
    let s = ui.global::<FbackupState>();
    let st = app.pages.fbackup.state.borrow();
    let busy = st.busy();
    s.set_loaded(st.loaded);
    s.set_job_total(st.jobs.len() as i32);
    s.set_job_current(if st.jobs.is_empty() {
        -1
    } else {
        st.current as i32
    });
    let problems = st
        .jobs
        .iter()
        .filter(|j| matches!(j.health, "failed" | "partial" | "missed"))
        .count();
    s.set_jobs_note(ss(match (st.jobs.len(), problems) {
        (0, _) => String::new(),
        (n, 0) => format!("{n} saved"),
        (n, p) => format!("{n} saved · {p} need a look"),
    }));
    let job = st.selected();
    s.set_has_job(job.is_some());
    s.set_job_name(ss(job.map(|j| j.name.as_str()).unwrap_or_default()));
    let (hw, ht) = health_badge(job.map_or("never", |j| j.health));
    s.set_health_word(ss(hw));
    s.set_health_tone(tone(ht));
    s.set_details(stats(st.details()));
    s.set_schedule_on(job.is_some_and(|j| j.schedule_on));
    s.set_schedule_busy(st.schedule_busy || busy);
    s.set_schedule_text(ss(st.schedule_text()));
    s.set_schedule_error(st.schedule_error.is_some());
    s.set_phase(match st.phase {
        Phase::Idle | Phase::Stopped => PagePhase::Idle,
        Phase::Working => PagePhase::Working,
        Phase::Stopping => PagePhase::Stopping,
        Phase::Done => PagePhase::Done,
        Phase::Problems => PagePhase::Problems,
        Phase::Failed => PagePhase::Failed,
    });
    s.set_busy(busy);
    s.set_op_title(ss(st.op_title()));
    let b = st.blocker(Op::Run);
    s.set_can_run(b.is_none());
    s.set_run_hint(ss(b.unwrap_or_default()));
    let (w, wt) = st.word();
    s.set_word(ss(w));
    s.set_word_tone(tone(wt));
    let (h, ht) = st.headline();
    s.set_headline(ss(h));
    s.set_headline_tone(tone(crate::status::line_tone(st.status(), ht)));
    s.set_fraction(if busy {
        st.fraction.map_or(-1.0, |f| f as f32)
    } else {
        -1.0
    });
    let results = st.result_rows().len();
    s.set_result_total(results as i32);
    if results == 0 {
        s.set_result_current(-1);
    }
    s.set_snapshot_total(st.snaps.len() as i32);
    s.set_snapshot_current(if st.snaps.is_empty() {
        -1
    } else {
        st.snap_current as i32
    });
    s.set_snapshots_error(!st.snaps_loading && st.snaps_error.is_some());
    s.set_snapshots_note(ss(if st.snaps_loading {
        "Reading the snapshots…".to_owned()
    } else if let Some(e) = &st.snaps_error {
        e.clone()
    } else if !st.snaps_problems.is_empty() {
        st.snaps_problems.join("\n")
    } else if let (Some(j), false) = (job, st.snaps.is_empty()) {
        format!(
            "{} of '{}' in {}, newest first",
            plural(st.snaps.len() as u64, "snapshot", "snapshots"),
            j.name,
            j.repo
        )
    } else {
        String::new()
    }));
    s.set_target(ss(st
        .target
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()));
    let b = st.blocker(Op::Restore);
    s.set_can_restore(b.is_none());
    s.set_restore_hint(ss(b.unwrap_or_default()));
    s.set_has_restored(!busy && matches!(st.outcome, Some(Outcome::Restored(_))));
    s.set_full(st.full);
    s.set_repair(st.repair);
    s.set_can_check(st.blocker(Op::Check).is_none());
    s.set_keep_last(st.keep(0) as i32);
    s.set_keep_daily(st.keep(1) as i32);
    s.set_keep_weekly(st.keep(2) as i32);
    s.set_keep_monthly(st.keep(3) as i32);
    s.set_keep_yearly(st.keep(4) as i32);
    s.set_policy_text(ss(if st.policy.is_empty() {
        "nothing".to_owned()
    } else {
        fb::policy_words(&st.policy)
    }));
    let d = st.decisions().len();
    s.set_decision_total(d as i32);
    if d == 0 {
        s.set_decision_current(-1);
    }
    s.set_can_dry_run(st.blocker(Op::DryRun).is_none());
    let b = st.blocker(Op::Prune);
    s.set_can_prune(b.is_none());
    s.set_prune_hint(ss(b.unwrap_or_default()));
    s.set_new_open(st.new_open);
    s.set_new_name(ss(&st.new.name));
    s.set_new_repo(ss(if st.new.repo.as_os_str().is_empty() {
        String::new()
    } else {
        st.new.repo.display().to_string()
    }));
    s.set_new_paths(ss(st
        .new
        .paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")));
    let b = st.new_blocker();
    s.set_can_add(b.is_none());
    s.set_add_hint(ss(st.new_error.clone().or(b).unwrap_or_default()));
    s.set_new_busy(st.new_busy);
    s.set_editing(st.editing.is_some());
    s.set_new_exclude(ss(&st.new_exclude));
    s.set_can_edit(job.is_some() && !st.new_busy && !busy);
    let db = st.delete_blocker();
    s.set_can_delete(job.is_some() && db.is_none());
    s.set_delete_hint(ss(db.unwrap_or_default()));
    // Keep rules stored with the job.
    let kb = st.keep_blocker();
    s.set_can_save_keep(kb.is_none() && !busy);
    s.set_keep_note(ss(match job.and_then(|j| j.keep).filter(|p| !p.is_empty()) {
        Some(p) if st.keep_changed() => format!(
            "Stored with the job: {}. Save these rules to apply them after each run.",
            fb::policy_words(&p)
        ),
        Some(p) => format!("The job keeps {} after each run.", fb::policy_words(&p)),
        None => "The job keeps every snapshot (no rules stored). Save these rules to apply them after each run.".into(),
    }));
    // The snapshot browser.
    let br = st.browser.as_ref();
    s.set_browsing(br.is_some());
    s.set_entry_total(br.map_or(0, |b| b.entries.len()) as i32);
    s.set_entry_current(br.and_then(|b| b.current).map_or(-1, |i| i as i32));
    s.set_browse_path(ss(br
        .map(|b| format!("{} : /{}", b.short, b.path))
        .unwrap_or_default()));
    s.set_browse_top(br.is_none_or(|b| b.path.is_empty()));
    s.set_browse_note(ss(match br {
        Some(b) if b.loading => "Reading the folder…".to_owned(),
        Some(b) => b.error.clone().unwrap_or_default(),
        None => String::new(),
    }));
    s.set_restore_text(ss(match br {
        Some(b) if !b.restore_paths().is_empty() => {
            let p = &b.restore_paths()[0];
            format!("Restore {}", p.rsplit('/').next().unwrap_or(p))
        }
        _ => "Restore snapshot".to_owned(),
    }));
    s.set_restore_what(ss(st.restore_what()));
    drop(st);
    render_rows(app);
}
