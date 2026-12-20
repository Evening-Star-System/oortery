//! The Syncs page: list saved jobs, create new ones, and run them with live progress.
//!
//! Jobs persist via esp-core; running drives the shared rcd daemon. Progress is polled on
//! the GTK main loop (one fast local `rclone rc` call per tick), which is plenty for the
//! handful of jobs this page shows; it moves to a worker thread only if that ever hitches.

use crate::Ui;
use adw::prelude::*;
use esp_core::smart::{Plan, Prepared};
use esp_core::{Endpoint, Job, JobStats, SyncMode};
use gtk::glib;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

/// Build the Syncs page. Returns the page, the job list to refresh, and the "New sync"
/// button for the caller to wire up.
pub fn page() -> (gtk::Widget, gtk::ListBox, gtk::Button) {
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(820);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 10);
    col.set_margin_top(24);
    col.set_margin_bottom(24);
    col.set_margin_start(24);
    col.set_margin_end(24);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let titles = gtk::Box::new(gtk::Orientation::Vertical, 2);
    titles.set_hexpand(true);
    let heading = gtk::Label::new(Some("Syncs"));
    heading.add_css_class("title-4");
    heading.set_xalign(0.0);
    let sub = gtk::Label::new(Some(
        "Copy a folder to a cloud and keep both in step. Best for files you actively work with.",
    ));
    sub.add_css_class("dim");
    sub.set_xalign(0.0);
    sub.set_wrap(true);
    titles.append(&crate::help::heading(&heading, &crate::help::SYNCS));
    titles.append(&sub);
    let new_btn = gtk::Button::builder()
        .label("New sync")
        .valign(gtk::Align::Center)
        .build();
    new_btn.add_css_class("suggested-action");
    header.append(&titles);
    header.append(&new_btn);
    header.set_margin_bottom(6);

    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);

    col.append(&header);
    col.append(&list);
    // Clamp(ScrolledWindow(content)): the clamp takes the window width and SHRINKS to it (so content
    // never clips horizontally on a narrow/scaled window), while the scroll inside handles vertical
    // overflow. The reverse nesting let the scroll give the clamp unbounded width, pinning it at 820.
    scroll.set_child(Some(&col));
    clamp.set_child(Some(&scroll));
    (clamp.upcast(), list, new_btn)
}

/// Rebuild the job list from the saved jobs.
pub fn refresh(ui: &Rc<Ui>) {
    while let Some(child) = ui.syncs_list.first_child() {
        ui.syncs_list.remove(&child);
    }
    let jobs = esp_core::load_jobs().unwrap_or_default();
    if jobs.is_empty() {
        let row = adw::ActionRow::builder()
            .title("No syncs yet")
            .css_classes(["empty-row"])
            .subtitle("Create a sync to keep two places in step.")
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("emblem-synchronizing-symbolic"));
        ui.syncs_list.append(&row);
        return;
    }
    for job in jobs {
        ui.syncs_list.append(&job_row(ui, job));
    }

    // Headless aids: drive the first job's Run or name-check through the real path once mapped.
    if crate::aid("ESP_AUTORUN").is_some() {
        activate_first("media-playback-start-symbolic", ui);
    }
    if crate::aid("ESP_PREFLIGHT_AUTORUN").is_some() {
        activate_first("edit-find-symbolic", ui);
    }
}

/// Headless aid: activate the first row's button with `icon` shortly after the page maps.
fn activate_first(icon: &'static str, ui: &Rc<Ui>) {
    if let Some(first) = ui.syncs_list.first_child() {
        if let Some(btn) = find_button(&first, icon) {
            glib::timeout_add_local_once(Duration::from_millis(800), move || {
                btn.activate();
            });
        }
    }
}

/// Depth-first search for a button with the given icon within a row (used by headless aids).
pub(crate) fn find_button(root: &gtk::Widget, icon: &str) -> Option<gtk::Button> {
    let mut stack = vec![root.clone()];
    while let Some(w) = stack.pop() {
        if let Ok(btn) = w.clone().downcast::<gtk::Button>() {
            if btn.icon_name().as_deref() == Some(icon) {
                return Some(btn);
            }
        }
        let mut child = w.first_child();
        while let Some(c) = child {
            stack.push(c.clone());
            child = c.next_sibling();
        }
    }
    None
}

/// Depth-first search for the Run button within a job row (used by the headless aid).
pub(crate) fn find_run_button(root: &gtk::Widget) -> Option<gtk::Button> {
    find_button(root, "media-playback-start-symbolic")
}

/// A durable status badge for a row, from a recorded outcome. `verify` picks backup-verify wording.
/// A failed outcome is styled danger so a problem reads at a glance. Shared by Syncs and Backups.
pub(crate) fn status_badge(o: esp_core::runlog::Outcome, verify: bool) -> gtk::Label {
    // `ago` takes elapsed seconds, not a timestamp.
    let age = esp_core::ago(esp_core::now_unix() - o.ts);
    let text = match (verify, o.ok, o.warning) {
        (true, true, _) => format!("Verified {age}"),
        (true, false, _) => format!("Verify failed {age}"),
        (false, true, true) => format!("Ran with warnings {age}"),
        (false, true, false) => format!("Ran ok {age}"),
        (false, false, _) => format!("Last run failed {age}"),
    };
    let lbl = gtk::Label::new(Some(&text));
    lbl.add_css_class("badge");
    lbl.set_valign(gtk::Align::Center);
    if !o.ok {
        lbl.add_css_class("danger");
    } else if o.warning {
        lbl.add_css_class("warning");
        lbl.set_tooltip_text(Some(
            "The last run finished, but some files could not be read. Diagnostics lists them.",
        ));
    }
    lbl
}

/// One job row: name, source to destination, a mode badge, a hidden progress bar, and Run.
fn job_row(ui: &Rc<Ui>, job: Job) -> adw::ActionRow {
    let base_subtitle = format!("{} to {}", job.src.display(), job.dst.display());
    let row = adw::ActionRow::builder()
        .title(&job.name)
        .subtitle(&base_subtitle)
        .build();
    row.add_prefix(&gtk::Image::from_icon_name("folder-remote-symbolic"));

    let badge = gtk::Label::new(Some(&job.mode.label().to_uppercase()));
    badge.add_css_class("badge");
    badge.set_valign(gtk::Align::Center);
    if job.mode.is_destructive() {
        badge.add_css_class("danger");
        badge.set_tooltip_text(Some(
            "Mirror deletes files on the destination that are not on the source.",
        ));
    }
    row.add_suffix(&badge);

    // A small badge when the sync runs on a schedule (with the pinned time, if any).
    if job.schedule != esp_core::Schedule::Manual {
        let sched_text = match (job.schedule, job.at) {
            (esp_core::Schedule::Daily, Some(dt)) => format!("Daily {}", dt.label(false)),
            (esp_core::Schedule::Weekly, Some(dt)) => format!("Weekly {}", dt.label(true)),
            (s, _) => s.label().to_string(),
        };
        let sb = gtk::Label::new(Some(&sched_text));
        sb.add_css_class("badge");
        sb.set_valign(gtk::Align::Center);
        sb.set_tooltip_text(Some("Runs automatically while Oortery is open."));
        row.add_suffix(&sb);
    }

    // Durable last-run status, so the row still says what happened after the toast fades.
    if let Some(o) = esp_core::runlog::last_outcome("sync", &job.id) {
        row.add_suffix(&status_badge(o, false));
    }

    let bar = gtk::ProgressBar::new();
    bar.set_valign(gtk::Align::Center);
    bar.set_width_request(150);
    bar.set_visible(false);
    row.add_suffix(&bar);

    // Pre-flight: catch names a strict cloud will silently drop, before they vanish.
    let check = crate::icon_button("edit-find-symbolic", "Check names for cloud problems");
    check.set_valign(gtk::Align::Center);
    check.add_css_class("flat");
    row.add_suffix(&check);
    let (ui_c, job_c) = (ui.clone(), job.clone());
    check.connect_clicked(move |_| present_preflight(&ui_c, &job_c));

    let run = crate::icon_button("media-playback-start-symbolic", "Run this sync now");
    run.set_valign(gtk::Align::Center);
    run.add_css_class("flat");
    row.add_suffix(&run);

    // Edit / Delete menu, plus (for syncs the manifest handles) a quiet "Re-check" that compares
    // against a fresh listing of the destination, for peace of mind.
    let (menu, edit_btn, del_btn, pop) = row_menu();
    row.add_suffix(&menu);
    let recheck_btn = gtk::Button::with_label("Re-check destination");
    recheck_btn.add_css_class("flat");
    recheck_btn.set_tooltip_text(Some(
        "Look at what is really on the destination and re-send anything missing",
    ));
    if esp_core::smart::applies(&job) {
        if let Some(b) = pop.child().and_then(|c| c.downcast::<gtk::Box>().ok()) {
            b.prepend(&recheck_btn);
        }
    }
    {
        let (ui_e, job_e, pop_e) = (ui.clone(), job.clone(), pop.clone());
        edit_btn.connect_clicked(move |_| {
            pop_e.popdown();
            present_new(&ui_e, Some(job_e.clone()));
        });
        let (ui_d, pop_d, id, nm) = (ui.clone(), pop.clone(), job.id.clone(), job.name.clone());
        del_btn.connect_clicked(move |_| {
            pop_d.popdown();
            confirm_delete(&ui_d, &nm, "sync", {
                let (ui2, id2) = (ui_d.clone(), id.clone());
                move || {
                    let mut jobs = esp_core::load_jobs().unwrap_or_default();
                    jobs.retain(|j| j.id != id2);
                    let _ = esp_core::save_jobs(&jobs);
                    refresh(&ui2);
                    rearm_live(&ui2, false);
                }
            });
        });
    }

    // Per-upload run/pause state: while a job runs, `running` holds its (port, group) so the same
    // button can STOP that specific upload (job/stopgroup); `paused` marks a stop the user asked for,
    // so the finish reads as "paused", not "failed". Resume is just running again (rclone skips the
    // files already copied).
    let running: Rc<RefCell<Option<(u16, String)>>> = Rc::new(RefCell::new(None));
    let paused = Rc::new(Cell::new(false));

    {
        let (ui_k, job_k, base_k, row_k, bar_k, run_k, running_k, paused_k, pop_k) = (
            ui.clone(),
            job.clone(),
            base_subtitle.clone(),
            row.clone(),
            bar.clone(),
            run.clone(),
            running.clone(),
            paused.clone(),
            pop.clone(),
        );
        recheck_btn.connect_clicked(move |_| {
            pop_k.popdown();
            if running_k.borrow().is_some() {
                ui_k.toast(&format!("{} is already running", job_k.name));
                return;
            }
            run_job(
                &ui_k, &job_k, &base_k, &row_k, &bar_k, &run_k, &running_k, &paused_k, true,
            );
        });
    }

    let ui2 = ui.clone();
    let row2 = row.clone();
    let bar2 = bar.clone();
    let run2 = run.clone();
    let running2 = running.clone();
    let paused2 = paused.clone();
    run.connect_clicked(move |btn| {
        if let Some((port, group)) = running2.borrow().clone() {
            // Pause this specific upload. The poll loop sees it finish and resets the row.
            paused2.set(true);
            let _ = esp_core::stop_group(port, &group);
            btn.set_sensitive(false);
            btn.set_tooltip_text(Some("Pausing\u{2026}"));
        } else {
            run_job(
                &ui2,
                &job,
                &base_subtitle,
                &row2,
                &bar2,
                &run2,
                &running2,
                &paused2,
                false,
            );
        }
    });
    row
}

/// Plan a run on a worker thread (walk the source, consult the manifest, maybe list the remote), then
/// hand the result back on the main loop. Planning touches the disk and possibly the network, so it
/// must never run on the GTK thread (that is the freeze this app already fixed once).
fn plan_then(
    port: u16,
    job: &Job,
    tag: &str,
    force: bool,
    on_ready: impl FnOnce(Prepared) + 'static,
) {
    let (tx, rx) = async_channel::bounded(1);
    let (job_t, tag_t) = (job.clone(), tag.to_string());
    std::thread::spawn(move || {
        let _ = tx.send_blocking(esp_core::smart::prepare(port, &job_t, &tag_t, force));
    });
    glib::spawn_future_local(async move {
        let prepared = rx.recv().await.unwrap_or_else(|_| {
            Prepared::Passthrough("the planner thread ended unexpectedly".into())
        });
        on_ready(prepared);
    });
}

/// Start rclone for a prepared run: only the planned files for a smart plan, the plain job otherwise.
fn start_prepared(
    rcd: &esp_core::Rcd,
    job: &Job,
    group: &str,
    plan: Option<&Plan>,
) -> anyhow::Result<i64> {
    rcd.start_job_planned(job, group, plan)
}

/// Record a finished smart run in the manifest, off the main thread (it may ask rclone which files
/// made it, which is a blocking subprocess call). A successful run stamps every planned file; a
/// failed or paused one stamps only what rclone confirms, so the rest simply go again next time.
fn commit_plan(plan: Plan, port: u16, group: String, success: bool) {
    std::thread::spawn(move || {
        let ok = if success {
            HashSet::new()
        } else {
            esp_core::smart::transferred_ok(port, &group)
        };
        if let Err(e) = esp_core::smart::commit(&plan, success, &ok) {
            esp_core::diag::error(format!("sync manifest update failed: {e:#}"));
        }
    });
}

/// Start a job on the daemon and poll its progress into the row until it finishes. While it runs, the
/// Run button becomes a Pause for THIS upload (`running` holds its port+group); a user pause sets
/// `paused` so the finish reads as "paused", not "failed", and the button returns to a play icon that
/// resumes. `force_recheck` is the row's "Re-check": compare against a fresh remote listing.
#[allow(clippy::too_many_arguments)]
fn run_job(
    ui: &Rc<Ui>,
    job: &Job,
    base_subtitle: &str,
    row: &adw::ActionRow,
    bar: &gtk::ProgressBar,
    run: &gtk::Button,
    running: &Rc<RefCell<Option<(u16, String)>>>,
    paused: &Rc<Cell<bool>>,
    force_recheck: bool,
) {
    // One run per job at a time, shared with the scheduler and live sync, so a click during a
    // scheduled run cannot start a duplicate against the same destination.
    if !ui.running_jobs.borrow_mut().insert(job.id.clone()) {
        ui.toast(&format!("{} is already running", job.name));
        return;
    }
    let rcd = match ui.ensure_rcd() {
        Ok(r) => r,
        Err(e) => {
            ui.running_jobs.borrow_mut().remove(&job.id);
            ui.fail("Could not start the engine", &format!("{e}"));
            return;
        }
    };
    let seq = ui.run_seq.get() + 1;
    ui.run_seq.set(seq);
    let group = format!("esp/{}/{seq}", job.id);

    // Checking phase: the button waits, the bar pulses, the row says what is happening. It counts as
    // active, so another sync finishing cannot rebuild the list (and this row) out from under it.
    ui.active_syncs.set(ui.active_syncs.get() + 1);
    ui.refresh_active_count();
    run.set_sensitive(false);
    run.set_tooltip_text(Some("Checking for changes\u{2026}"));
    bar.set_visible(true);
    bar.pulse();
    row.set_subtitle(if force_recheck {
        "Re-checking the destination\u{2026}"
    } else {
        "Checking for changes\u{2026}"
    });

    let (ui_r, job_r, base_r, row_r, bar_r, run_r, running_r, paused_r) = (
        ui.clone(),
        job.clone(),
        base_subtitle.to_string(),
        row.clone(),
        bar.clone(),
        run.clone(),
        running.clone(),
        paused.clone(),
    );
    plan_then(
        rcd.port(),
        job,
        &group.clone(),
        force_recheck,
        move |prepared| {
            let reset_idle = |msg: &str| {
                ui_r.running_jobs.borrow_mut().remove(&job_r.id);
                ui_r.active_syncs
                    .set(ui_r.active_syncs.get().saturating_sub(1));
                ui_r.refresh_active_count();
                run_r.set_sensitive(true);
                run_r.set_tooltip_text(Some("Run this sync now"));
                bar_r.set_visible(false);
                row_r.set_subtitle(&base_r);
                ui_r.toast(msg);
            };
            let plan = match prepared {
                Prepared::Smart(p) if p.is_noop() => {
                    esp_core::smart::discard(&p);
                    let _ = esp_core::runlog::record_success("sync", &job_r.id);
                    esp_core::runlog::record_outcome("sync", &job_r.id, true);
                    reset_idle(&format!("{}: {}", job_r.name, p.summary()));
                    refresh_if_idle(&ui_r);
                    return;
                }
                Prepared::Smart(p) => Some(p),
                Prepared::Passthrough(why) => {
                    esp_core::diag::info(format!(
                        "sync '{}' using plain compare: {why}",
                        job_r.name
                    ));
                    None
                }
            };
            let Some(rcd) = ui_r.rcd.borrow().as_ref().cloned() else {
                if let Some(p) = &plan {
                    esp_core::smart::discard(p);
                }
                reset_idle("The engine stopped before the sync could start");
                return;
            };
            let jobid = match start_prepared(&rcd, &job_r, &group, plan.as_ref()) {
                Ok(id) => id,
                Err(e) => {
                    if let Some(p) = &plan {
                        esp_core::smart::discard(p);
                    }
                    // A job error is this job's error. Forget the daemon only if it really died, so a
                    // refused sync never takes the mounts and their uploads down with it.
                    ui_r.forget_rcd_if_dead(&rcd);
                    reset_idle(&format!("Could not start the sync: {e}"));
                    return;
                }
            };
            if let Some(p) = &plan {
                ui_r.toast(&format!("{}: {}", job_r.name, p.summary()));
            }
            poll_run(
                &ui_r,
                &job_r,
                &base_r,
                &row_r,
                &bar_r,
                &run_r,
                &running_r,
                &paused_r,
                rcd.port(),
                group,
                jobid,
                plan,
            );
        },
    );
}

/// Poll a started run into its row until it finishes, then record the outcome (and the manifest).
#[allow(clippy::too_many_arguments)]
fn poll_run(
    ui: &Rc<Ui>,
    job: &Job,
    base_subtitle: &str,
    row: &adw::ActionRow,
    bar: &gtk::ProgressBar,
    run: &gtk::Button,
    running: &Rc<RefCell<Option<(u16, String)>>>,
    paused: &Rc<Cell<bool>>,
    port: u16,
    group: String,
    jobid: i64,
    plan: Option<Plan>,
) {
    paused.set(false);
    *running.borrow_mut() = Some((port, group.clone()));
    // The button now PAUSES this upload (it stays sensitive, unlike before).
    run.set_sensitive(true);
    run.set_icon_name("media-playback-pause-symbolic");
    run.set_tooltip_text(Some("Pause this upload"));
    bar.set_visible(true);
    bar.set_fraction(0.0);
    row.set_subtitle("Starting...");
    // (Already counted active since the checking phase began in run_job.)

    let ui_p = ui.clone();
    let row_p = row.clone();
    let bar_p = bar.clone();
    let run_p = run.clone();
    let running_p = running.clone();
    let paused_p = paused.clone();
    let base = base_subtitle.to_string();
    let name = job.name.clone();
    let job_id = job.id.clone();
    let mut plan = plan;
    glib::timeout_add_local(Duration::from_millis(250), move || {
        let Some(rcd) = ui_p.rcd.borrow().as_ref().cloned() else {
            // The engine was dropped mid-run (it died, or the app is closing): put the row back and
            // stop counting this sync as running, so the tray never says a sync runs forever.
            ui_p.running_jobs.borrow_mut().remove(&job_id);
            if let Some(p) = plan.take() {
                esp_core::smart::discard(&p);
            }
            *running_p.borrow_mut() = None;
            run_p.set_sensitive(true);
            run_p.set_icon_name("media-playback-start-symbolic");
            run_p.set_tooltip_text(Some("Run this sync now"));
            bar_p.set_visible(false);
            row_p.set_subtitle(&base);
            ui_p.active_syncs
                .set(ui_p.active_syncs.get().saturating_sub(1));
            ui_p.refresh_active_count();
            if !ui_p.shutting_down.get() {
                esp_core::runlog::record_outcome("sync", &job_id, false);
                esp_core::diag::error(format!(
                    "Sync \"{name}\" did not finish: the engine stopped"
                ));
            }
            return glib::ControlFlow::Break;
        };
        let stats = rcd.job_stats(&group);
        // Show real progress once the total is known; until then (scanning, or a backend with no
        // total) pulse so the bar shows motion instead of sitting frozen at 0.
        if stats.total_known() {
            bar_p.set_fraction(stats.fraction());
        } else if stats.active_without_total() {
            bar_p.pulse();
        }
        row_p.set_subtitle(&progress_text(&stats));

        let done = |message: String| {
            // Back to a resume-able play button, no longer mid-run.
            *running_p.borrow_mut() = None;
            ui_p.running_jobs.borrow_mut().remove(&job_id);
            run_p.set_sensitive(true);
            run_p.set_icon_name("media-playback-start-symbolic");
            run_p.set_tooltip_text(Some("Run this sync now"));
            bar_p.set_visible(false);
            row_p.set_subtitle(&base);
            let left = ui_p.active_syncs.get().saturating_sub(1);
            ui_p.active_syncs.set(left);
            ui_p.refresh_active_count();
            ui_p.toast(&message);
        };

        match rcd.job_status(jobid) {
            Ok(st) if st.finished => {
                if let Some(p) = plan.take() {
                    commit_plan(p, rcd.port(), group.clone(), st.success);
                }
                // Check success first: if the job actually completed, report that even if the user
                // clicked Pause in the brief window before this poll saw it finish.
                if st.success {
                    let _ = esp_core::runlog::record_success("sync", &job_id);
                    esp_core::runlog::record_outcome("sync", &job_id, true);
                    // Tally what this sync moved to safety for the "protected by Oortery" total.
                    let _ = esp_core::record_protected(stats.bytes.max(0) as u64);
                    done(format!("{name} finished"));
                    refresh_if_idle(&ui_p);
                } else if paused_p.get() {
                    // The user paused this upload; it is not a failure. Resume by running again.
                    done(format!("{name} paused - click play to resume"));
                    run_p.set_tooltip_text(Some("Resume this sync"));
                } else {
                    esp_core::runlog::record_outcome("sync", &job_id, false);
                    done(format!("{name} failed: {}", st.error));
                    refresh_if_idle(&ui_p);
                }
                glib::ControlFlow::Break
            }
            Ok(_) => glib::ControlFlow::Continue,
            Err(e) => {
                if let Some(p) = plan.take() {
                    esp_core::smart::discard(&p);
                }
                if !ui_p.shutting_down.get() {
                    esp_core::runlog::record_outcome("sync", &job_id, false);
                    esp_core::diag::error(format!(
                        "Sync \"{name}\" lost contact with the engine: {e}"
                    ));
                }
                done(format!("{name} lost contact with the engine: {e}"));
                glib::ControlFlow::Break
            }
        }
    });
}

/// Scan the sync's local source for names a strict cloud backend (OneDrive, SharePoint, any
/// case-insensitive target) would silently refuse, and show what it finds. Runs the walk on a
/// worker thread so a big tree never freezes the UI.
fn present_preflight(ui: &Rc<Ui>, job: &Job) {
    if job.src.remote.is_some() {
        ui.toast("Name checks run on a source folder on this computer.");
        return;
    }
    let source = job.src.path.clone();

    let dialog = adw::Dialog::builder()
        .title("Check names")
        .content_width(540)
        .content_height(560)
        .build();
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);
    let spinner = crate::spinner::celestial();
    spinner.set_margin_top(16);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&list));
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_top(10);
    body.set_margin_bottom(12);
    body.set_margin_start(12);
    body.set_margin_end(12);
    body.append(&spinner);
    body.append(&scroll);
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    tv.set_content(Some(&body));
    dialog.set_child(Some(&tv));

    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        // Cap the report so a pathological tree cannot run away; 200 examples is plenty to act on.
        let out = esp_core::scan_dir(std::path::Path::new(&source), 200).map_err(|e| e.to_string());
        let _ = tx.send_blocking(out);
    });

    let (list_c, spinner_c) = (list.clone(), spinner.clone());
    glib::spawn_future_local(async move {
        let res = rx.recv().await;
        spinner_c.set_visible(false);
        match res {
            Ok(Ok((hazards, _))) if hazards.is_empty() => {
                let row = adw::ActionRow::builder()
                    .title("No problems found")
                    .subtitle("Every name here should sync to any cloud.")
                    .build();
                row.add_prefix(&gtk::Image::from_icon_name("emblem-ok-symbolic"));
                list_c.append(&row);
            }
            Ok(Ok((hazards, capped))) => {
                for h in &hazards {
                    let row = adw::ActionRow::builder()
                        .title(&h.path)
                        .subtitle(h.issue.summary())
                        .build();
                    row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
                    list_c.append(&row);
                }
                if capped {
                    let row = adw::ActionRow::builder()
                        .title("More not shown")
                        .subtitle("Stopped after the first 200 so the check stays fast.")
                        .build();
                    list_c.append(&row);
                }
            }
            Ok(Err(e)) => {
                let row = adw::ActionRow::builder()
                    .title("Could not check the folder")
                    .subtitle(&e)
                    .build();
                row.add_prefix(&gtk::Image::from_icon_name("dialog-error-symbolic"));
                list_c.append(&row);
            }
            Err(_) => {}
        }
    });

    dialog.present(Some(&ui.window));
}

/// Refresh the Syncs list only when no sync is running, so rebuilding the rows (to update a status
/// badge after a run) never tears down a DIFFERENT row whose job is mid-run. Rebuilding a running
/// row would reset its Pause button and progress, orphan its poll, and let a second click start a
/// duplicate run. When syncs are still in flight we skip the refresh; their badges update once the
/// last one finishes (or on the next page build).
fn refresh_if_idle(ui: &Rc<Ui>) {
    if ui.active_syncs.get() == 0 {
        refresh(ui);
    }
}

/// Run a job from the scheduler, with no row to drive. Plans it off-thread, starts it on the daemon,
/// and reports the outcome by toast; the Activity page shows live progress. Keeps the active-sync
/// count honest.
pub(crate) fn run_detached(ui: &Rc<Ui>, job: &Job) {
    // Never overlap a run with itself: a slow scheduled job on its next tick, a live job re-triggered
    // while still running, or a manual run in progress, is skipped until the current run finishes.
    if !ui.running_jobs.borrow_mut().insert(job.id.clone()) {
        return;
    }
    let rcd = match ui.ensure_rcd() {
        Ok(r) => r,
        Err(_) if ui.shutting_down.get() => {
            // Quitting: no new run starts, and that is not a failure to report.
            ui.running_jobs.borrow_mut().remove(&job.id);
            return;
        }
        Err(e) => {
            esp_core::runlog::record_outcome("sync", &job.id, false);
            crate::notify::failure(
                ui,
                &job.id,
                &format!("Sync \u{201c}{}\u{201d} did not run", job.name),
                &format!("The engine could not start: {e}"),
            );
            ui.running_jobs.borrow_mut().remove(&job.id);
            return;
        }
    };
    let seq = ui.run_seq.get() + 1;
    ui.run_seq.set(seq);
    let group = format!("oortery/{}/{seq}", job.id);
    let (ui_r, job_r) = (ui.clone(), job.clone());
    plan_then(rcd.port(), job, &group.clone(), false, move |prepared| {
        let clear = || {
            ui_r.running_jobs.borrow_mut().remove(&job_r.id);
        };
        let plan = match prepared {
            Prepared::Smart(p) if p.is_noop() => {
                // Nothing changed: a quiet success, no toast (live sync would otherwise chatter).
                esp_core::smart::discard(&p);
                let _ = esp_core::runlog::record_success("sync", &job_r.id);
                esp_core::runlog::record_outcome("sync", &job_r.id, true);
                clear();
                return;
            }
            Prepared::Smart(p) => Some(p),
            Prepared::Passthrough(why) => {
                esp_core::diag::info(format!("sync '{}' using plain compare: {why}", job_r.name));
                None
            }
        };
        let Some(rcd) = ui_r.rcd.borrow().as_ref().cloned() else {
            if let Some(p) = &plan {
                esp_core::smart::discard(p);
            }
            // Quitting stops the engine on purpose; that is not a failure to report.
            if !ui_r.shutting_down.get() {
                esp_core::runlog::record_outcome("sync", &job_r.id, false);
                crate::notify::failure(
                    &ui_r,
                    &job_r.id,
                    &format!("Sync \u{201c}{}\u{201d} did not run", job_r.name),
                    "The engine stopped before the sync could start. It will try again next time.",
                );
            }
            clear();
            return;
        };
        let jobid = match start_prepared(&rcd, &job_r, &group, plan.as_ref()) {
            Ok(id) => id,
            Err(e) => {
                if let Some(p) = &plan {
                    esp_core::smart::discard(p);
                }
                ui_r.forget_rcd_if_dead(&rcd);
                esp_core::runlog::record_outcome("sync", &job_r.id, false);
                crate::notify::failure(
                    &ui_r,
                    &job_r.id,
                    &format!("Sync \u{201c}{}\u{201d} did not run", job_r.name),
                    &format!("It could not start: {e}"),
                );
                clear();
                return;
            }
        };
        ui_r.active_syncs.set(ui_r.active_syncs.get() + 1);
        ui_r.refresh_active_count();
        let started = match &plan {
            Some(p) => format!("Sync '{}': {}", job_r.name, p.summary()),
            None => format!("Scheduled sync '{}' started", job_r.name),
        };
        ui_r.toast(&started);
        poll_detached(&ui_r, &job_r, group, jobid, plan);
    });
}

/// How many unanswered status polls in a row mean the engine is gone, without a liveness answer.
const LOST_AFTER_ERRORS: u32 = 3;

/// Watch a detached (scheduled or live) sync until it ends. Every way out records the outcome,
/// gives back its slot in `active_syncs` (so the Overview and the tray stop saying it runs), logs,
/// and tells the user when it did not succeed, also when the window is hidden.
///
/// A status poll that fails once is not a lost engine: a busy daemon can miss one. The run counts
/// as lost after `LOST_AFTER_ERRORS` failed polls in a row, or sooner when a liveness check says
/// the engine no longer answers. That check can block for seconds, so it runs on a worker thread and
/// its answer comes back over a channel; the main loop never waits on it.
fn poll_detached(ui: &Rc<Ui>, job: &Job, group: String, jobid: i64, plan: Option<Plan>) {
    let (ui_p, name, job_id) = (ui.clone(), job.name.clone(), job.id.clone());
    let mut plan = plan;
    let mut errors = 0u32;
    let (alive_tx, alive_rx) = async_channel::bounded::<bool>(1);
    let checking = Cell::new(false);
    glib::timeout_add_local(Duration::from_millis(400), move || {
        // Every way this run ends without a status from rclone (engine gone or not answering).
        let lost = |plan: &mut Option<Plan>, why: &str| {
            if let Some(p) = plan.take() {
                esp_core::smart::discard(&p);
            }
            ui_p.running_jobs.borrow_mut().remove(&job_id);
            let left = ui_p.active_syncs.get().saturating_sub(1);
            ui_p.active_syncs.set(left);
            ui_p.refresh_active_count();
            esp_core::runlog::record_outcome("sync", &job_id, false);
            if ui_p.shutting_down.get() {
                // Quitting stops the engine on purpose: log it, no alert.
                esp_core::diag::info(format!("sync '{name}' stopped by quit: {why}"));
            } else {
                crate::notify::failure(
                    &ui_p,
                    &job_id,
                    &format!("Sync \u{201c}{name}\u{201d} did not finish"),
                    &format!("{why}. It will run again next time."),
                );
            }
            refresh_if_idle(&ui_p);
        };

        let Some(rcd) = ui_p.rcd.borrow().as_ref().cloned() else {
            lost(&mut plan, "The engine stopped while it was running");
            return glib::ControlFlow::Break;
        };
        // A liveness answer from an earlier tick: a dead engine ends the run now.
        if let Ok(alive) = alive_rx.try_recv() {
            checking.set(false);
            if !alive {
                lost(
                    &mut plan,
                    "The engine stopped answering while it was running",
                );
                ui_p.forget_rcd_if_dead(&rcd);
                return glib::ControlFlow::Break;
            }
        }
        match rcd.job_status(jobid) {
            Ok(st) if st.finished => {
                if let Some(p) = plan.take() {
                    commit_plan(p, rcd.port(), group.clone(), st.success);
                }
                ui_p.running_jobs.borrow_mut().remove(&job_id);
                let left = ui_p.active_syncs.get().saturating_sub(1);
                ui_p.active_syncs.set(left);
                ui_p.refresh_active_count();
                esp_core::runlog::record_outcome("sync", &job_id, st.success);
                if st.success {
                    let _ = esp_core::runlog::record_success("sync", &job_id);
                    // Tally what this scheduled sync moved to safety.
                    let moved = rcd.job_stats(&group).bytes.max(0) as u64;
                    let _ = esp_core::record_protected(moved);
                    ui_p.toast(&format!("Scheduled '{name}' finished"));
                } else {
                    crate::notify::failure(
                        &ui_p,
                        &job_id,
                        &format!("Sync \u{201c}{name}\u{201d} failed"),
                        &st.error,
                    );
                }
                refresh_if_idle(&ui_p);
                glib::ControlFlow::Break
            }
            Ok(_) => {
                errors = 0;
                glib::ControlFlow::Continue
            }
            Err(e) => {
                errors += 1;
                if errors >= LOST_AFTER_ERRORS {
                    lost(
                        &mut plan,
                        &format!("Lost contact with the engine while it was running ({e})"),
                    );
                    ui_p.forget_rcd_if_dead(&rcd);
                    return glib::ControlFlow::Break;
                }
                if !checking.get() {
                    checking.set(true);
                    let (tx, port) = (alive_tx.clone(), rcd.port());
                    std::thread::spawn(move || {
                        let _ = tx.send_blocking(esp_core::engine::is_alive(port));
                    });
                }
                glib::ControlFlow::Continue
            }
        }
    });
}

/// (Re)build the live-sync watcher from the current Live jobs that have a local source, and arm the
/// receiver the poll drains. Called at startup and whenever jobs change. In portable mode nothing is
/// armed (auto-run is deliberately disabled there). When `catch_up` is true, each live job is run
/// once now, to cover edits made while the app was closed.
pub(crate) fn rearm_live(ui: &Rc<Ui>, catch_up: bool) {
    // Drop any existing watcher first (stops its threads) before building the new one. (Portable
    // mode never produces Live jobs: import_bundle resets every schedule to Manual, so there is
    // nothing to arm there.)
    *ui.live_watcher.borrow_mut() = None;
    *ui.live_rx.borrow_mut() = None;
    let jobs = esp_core::load_jobs().unwrap_or_default();
    let live: Vec<Job> = jobs
        .into_iter()
        .filter(|j| j.schedule.is_live() && j.src.remote.is_none() && !j.src.path.is_empty())
        .collect();
    if live.is_empty() {
        return;
    }
    let watched: Vec<(String, std::path::PathBuf)> = live
        .iter()
        .map(|j| (j.id.clone(), std::path::PathBuf::from(&j.src.path)))
        .collect();
    match esp_core::watch::start(watched) {
        Ok((watcher, rx)) => {
            *ui.live_watcher.borrow_mut() = Some(watcher);
            *ui.live_rx.borrow_mut() = Some(rx);
        }
        Err(e) => esp_core::diag::info(format!("Live-sync watcher could not start: {e}")),
    }
    if catch_up {
        for j in &live {
            run_detached(ui, j);
        }
    }
}

/// Start the single, app-lifetime poll that drains the live watcher's channel and runs the changed
/// job. One timer serves whatever watcher is armed. An id that fires while its job is still running
/// is NOT dropped (which would lose the most recent edit): it is held in `dirty` and retried once the
/// run finishes, so "pushes edits as they happen" holds even across a long in-flight run.
pub(crate) fn start_live_poll(ui: &Rc<Ui>) {
    let ui = ui.clone();
    let dirty: Rc<RefCell<std::collections::HashSet<String>>> =
        Rc::new(RefCell::new(std::collections::HashSet::new()));
    glib::timeout_add_local(Duration::from_millis(500), move || {
        // Every fired id becomes (or stays) dirty, so a burst during a run is remembered.
        if let Some(rx) = ui.live_rx.borrow().as_ref() {
            while let Ok(id) = rx.try_recv() {
                dirty.borrow_mut().insert(id);
            }
        }
        // Run each dirty id whose job is not already running; leave the rest for a later tick.
        let ready: Vec<String> = {
            let d = dirty.borrow();
            let running = ui.running_jobs.borrow();
            d.iter()
                .filter(|id| !running.contains(*id))
                .cloned()
                .collect()
        };
        for id in ready {
            dirty.borrow_mut().remove(&id);
            if let Some(job) = esp_core::load_jobs()
                .unwrap_or_default()
                .into_iter()
                .find(|j| j.id == id)
            {
                run_detached(&ui, &job);
            }
        }
        glib::ControlFlow::Continue
    });
}

/// The new-/edit-sync dialog: name, a source and destination built from configured remotes or
/// a local path, and a mode. `edit` prefills it and saves over the same job. Refreshes after.
pub fn present_new(ui: &Rc<Ui>, edit: Option<Job>) {
    let remotes = esp_core::list_remotes().unwrap_or_default();
    // Combo options: index 0 is this computer (local), then each configured remote.
    let mut options: Vec<Option<String>> = vec![None];
    let mut labels: Vec<String> = vec!["This computer".to_string()];
    for r in &remotes {
        options.push(Some(r.name.clone()));
        labels.push(format!(
            "{} ({})",
            r.name,
            esp_core::backend_label(&r.backend)
        ));
    }
    let label_refs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();

    let dialog = adw::Dialog::builder()
        .title(if edit.is_some() {
            "Edit sync"
        } else {
            "New sync"
        })
        .content_width(560)
        .content_height(620)
        .build();

    let prefs = adw::PreferencesPage::new();

    let gname = adw::PreferencesGroup::builder().title("Sync").build();
    let name_row = adw::EntryRow::builder().title("Name").build();
    gname.add(&name_row);
    prefs.add(&gname);

    let gsrc = adw::PreferencesGroup::builder()
        .title("Source")
        .description("Where files are read from.")
        .build();
    let (src_combo, src_path, src_browse) = endpoint_rows(&label_refs);
    gsrc.add(&src_combo);
    gsrc.add(&src_path);
    prefs.add(&gsrc);
    wire_browse(ui, options.clone(), &src_combo, &src_path, &src_browse);

    let gdst = adw::PreferencesGroup::builder()
        .title("Destination")
        .description("Where files are written to.")
        .build();
    let (dst_combo, dst_path, dst_browse) = endpoint_rows(&label_refs);
    gdst.add(&dst_combo);
    gdst.add(&dst_path);
    prefs.add(&gdst);
    wire_browse(ui, options.clone(), &dst_combo, &dst_path, &dst_browse);

    // What happens, as two clear choices with the consequence spelled out on each, so the
    // destructive one can never be picked without seeing that it deletes. Copy is the safe default.
    let gmode = adw::PreferencesGroup::builder()
        .title("What happens")
        .build();
    let copy_radio = gtk::CheckButton::new();
    copy_radio.set_valign(gtk::Align::Center);
    let copy_row = adw::ActionRow::builder()
        .title("Copy")
        .subtitle("Adds new and changed files to the destination. Nothing is ever deleted.")
        .activatable(true)
        .build();
    copy_row.add_prefix(&copy_radio);
    copy_row.set_activatable_widget(Some(&copy_radio));
    let mirror_radio = gtk::CheckButton::new();
    mirror_radio.set_valign(gtk::Align::Center);
    mirror_radio.set_group(Some(&copy_radio));
    let mirror_row = adw::ActionRow::builder()
        .title("Mirror")
        .subtitle(
            "Makes the destination match the source exactly. Files only on the destination are \
             deleted.",
        )
        .activatable(true)
        .build();
    mirror_row.add_prefix(&mirror_radio);
    mirror_row.set_activatable_widget(Some(&mirror_radio));
    let warn_icon = gtk::Image::from_icon_name("dialog-warning-symbolic");
    warn_icon.set_tooltip_text(Some("Mirror can delete files on the destination."));
    mirror_row.add_suffix(&warn_icon);
    copy_radio.set_active(true);
    gmode.add(&copy_row);
    gmode.add(&mirror_row);
    prefs.add(&gmode);

    // When: run on its own, on a schedule (while Oortery is open), optionally at a chosen time.
    let (init_sched, init_at) = edit
        .as_ref()
        .map(|j| (j.schedule, j.at))
        .unwrap_or((esp_core::Schedule::Manual, None));
    let (gwhen, sched_read) = schedule_picker(init_sched, init_at, true);
    prefs.add(&gwhen);

    // Prefill when editing an existing job.
    if let Some(j) = &edit {
        name_row.set_text(&j.name);
        src_combo.set_selected(combo_index_for(&options, &j.src));
        src_path.set_text(&j.src.path);
        dst_combo.set_selected(combo_index_for(&options, &j.dst));
        dst_path.set_text(&j.dst.path);
        mirror_radio.set_active(j.mode == SyncMode::Mirror);
        copy_radio.set_active(j.mode != SyncMode::Mirror);
    }

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&prefs));

    let header = adw::HeaderBar::new();
    let create = gtk::Button::with_label(if edit.is_some() { "Save" } else { "Create" });
    create.add_css_class("suggested-action");
    header.pack_end(&create);
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.set_content(Some(&scroll));
    dialog.set_child(Some(&tv));

    let ui2 = ui.clone();
    let dlg2 = dialog.clone();
    let edit_id = edit.as_ref().map(|j| j.id.clone());
    // Preserve the last-run time across an edit so changing the schedule does not re-trigger it.
    let prev_last_run = edit.as_ref().and_then(|j| j.last_run);
    create.connect_clicked(move |_| {
        let name = name_row.text().trim().to_string();
        if name.is_empty() {
            ui2.toast("Give the sync a name.");
            return;
        }
        let src = endpoint_from(&options, src_combo.selected(), &src_path.text());
        let dst = endpoint_from(&options, dst_combo.selected(), &dst_path.text());
        if let Err(msg) = validate(&src, "Source").and_then(|_| validate(&dst, "Destination")) {
            ui2.toast(&msg);
            return;
        }
        let mode = if mirror_radio.is_active() {
            SyncMode::Mirror
        } else {
            SyncMode::Copy
        };
        let (schedule, at) = sched_read();
        // Live sync watches a local folder, so it only makes sense with a source on this computer.
        if schedule.is_live() && src.remote.is_some() {
            ui2.toast("Live sync needs a folder on this computer as the Source.");
            return;
        }
        let mut jobs = esp_core::load_jobs().unwrap_or_default();
        let id = match &edit_id {
            Some(id) => id.clone(),
            None => esp_core::slug_id(&name, &jobs),
        };
        let new_job = Job {
            id: id.clone(),
            name: name.clone(),
            src,
            dst,
            mode,
            schedule,
            last_run: prev_last_run,
            at,
        };
        match jobs.iter().position(|j| j.id == id) {
            Some(pos) => jobs[pos] = new_job,
            None => jobs.push(new_job),
        }
        match esp_core::save_jobs(&jobs) {
            Ok(()) => {
                dlg2.close();
                refresh(&ui2);
                // A Live job's watcher must reflect the new/edited job set.
                rearm_live(&ui2, false);
                ui2.toast(&format!("Saved {name}"));
                crate::prefs::nudge_run_on_time(&ui2, schedule);
            }
            Err(e) => ui2.toast(&format!("Could not save: {e}")),
        }
    });

    dialog.present(Some(&ui.window));
}

/// A remote-or-local combo, a path entry, and a Browse button (returned to be wired).
pub(crate) fn endpoint_rows(labels: &[&str]) -> (adw::ComboRow, adw::EntryRow, gtk::Button) {
    let model = gtk::StringList::new(labels);
    let combo = adw::ComboRow::builder()
        .title("Location")
        .model(&model)
        .build();
    let path = adw::EntryRow::builder().title("Path").build();
    let browse = crate::icon_button("folder-open-symbolic", "Browse folders");
    browse.set_valign(gtk::Align::Center);
    browse.add_css_class("flat");
    path.add_suffix(&browse);
    (combo, path, browse)
}

/// Open the folder browser for this side's selected location, writing the pick back to `path`.
pub(crate) fn wire_browse(
    ui: &Rc<Ui>,
    options: Vec<Option<String>>,
    combo: &adw::ComboRow,
    path: &adw::EntryRow,
    browse: &gtk::Button,
) {
    let ui = ui.clone();
    let combo = combo.clone();
    let path = path.clone();
    browse.connect_clicked(move |_| {
        let remote = options
            .get(combo.selected() as usize)
            .and_then(|o| o.clone());
        let is_local = remote.is_none();
        let fs = match &remote {
            Some(r) => format!("{r}:"),
            None => "/".to_string(),
        };
        // Start where the entry already points (local paths are absolute; the fs root is "/").
        // For a fresh local pick, open at the user's home (OS-aware) since that is what most
        // people back up; the browser can still navigate up to the root.
        let cur = path.text().to_string();
        let start = if is_local {
            if cur.is_empty() {
                crate::folder_browser::local_default_start()
            } else {
                cur.trim_start_matches('/').to_string()
            }
        } else if cur.is_empty() {
            // Land in the remote's bucket (its stored root) instead of the account root, which a
            // bucket-scoped key cannot list.
            remote
                .as_deref()
                .and_then(esp_core::roots::get)
                .unwrap_or_default()
        } else {
            cur
        };
        let path_w = path.clone();
        let on_pick: Rc<dyn Fn(String)> = Rc::new(move |sub: String| {
            path_w.set_text(&if is_local { format!("/{sub}") } else { sub });
        });
        crate::folder_browser::present(&ui, fs, start, on_pick);
    });
}

/// Reads the current schedule choice (cadence and optional pinned time) from a schedule picker.
pub(crate) type ScheduleRead = Rc<dyn Fn() -> (esp_core::Schedule, Option<esp_core::DayTime>)>;

/// A schedule picker for the New-sync / New-backup dialogs: the cadence chooser, plus a time of day
/// (and a weekday for Weekly) that appear only when Daily or Weekly is chosen. Returns the group to
/// drop into a dialog and a reader for the current choice. Shared by both dialogs.
///
/// `allow_live` adds the event-driven "Live" option (syncs only); it is gated to a local source at
/// save time, since only a local folder can be watched.
pub(crate) fn schedule_picker(
    initial: esp_core::Schedule,
    at: Option<esp_core::DayTime>,
    allow_live: bool,
) -> (adw::PreferencesGroup, ScheduleRead) {
    use esp_core::{DayTime, Schedule};
    // Options in display order. Live goes first when offered, so the live-sync choice is the top one.
    let mut opts: Vec<Schedule> = Vec::new();
    if allow_live {
        opts.push(Schedule::Live);
    }
    opts.extend(Schedule::ALL);
    let opts = Rc::new(opts);
    let group = adw::PreferencesGroup::builder().title("Schedule").build();
    let labels: Vec<&str> = opts.iter().map(|s| s.label()).collect();
    let combo = adw::ComboRow::builder()
        .title("Run automatically")
        .subtitle("Runs while Oortery is open.")
        .model(&gtk::StringList::new(&labels))
        .build();
    combo.set_selected(opts.iter().position(|&x| x == initial).unwrap_or(0) as u32);
    group.add(&combo);

    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    let weekday = adw::ComboRow::builder()
        .title("Day of week")
        .model(&gtk::StringList::new(&DAYS))
        .build();
    group.add(&weekday);

    let hour = adw::SpinRow::builder()
        .title("Hour")
        .adjustment(&gtk::Adjustment::new(2.0, 0.0, 23.0, 1.0, 5.0, 0.0))
        .build();
    let minute = adw::SpinRow::builder()
        .title("Minute")
        .adjustment(&gtk::Adjustment::new(0.0, 0.0, 59.0, 1.0, 10.0, 0.0))
        .build();
    group.add(&hour);
    group.add(&minute);

    if let Some(dt) = at {
        hour.set_value(dt.hour as f64);
        minute.set_value(dt.minute as f64);
        weekday.set_selected(dt.weekday as u32);
    }

    let vis = {
        let (w, h, m) = (weekday.clone(), hour.clone(), minute.clone());
        move |s: Schedule| {
            let timed = matches!(s, Schedule::Daily | Schedule::Weekly);
            h.set_visible(timed);
            m.set_visible(timed);
            w.set_visible(matches!(s, Schedule::Weekly));
        }
    };
    vis(initial);
    let opts_v = opts.clone();
    combo.connect_selected_notify(move |c| {
        let s = *opts_v
            .get(c.selected() as usize)
            .unwrap_or(&Schedule::Manual);
        vis(s);
    });

    let read: ScheduleRead = {
        let (combo, weekday, hour, minute, opts) = (
            combo.clone(),
            weekday.clone(),
            hour.clone(),
            minute.clone(),
            opts.clone(),
        );
        Rc::new(move || {
            let s = *opts
                .get(combo.selected() as usize)
                .unwrap_or(&Schedule::Manual);
            let at = match s {
                Schedule::Daily => Some(DayTime {
                    hour: hour.value() as u8,
                    minute: minute.value() as u8,
                    weekday: 0,
                }),
                Schedule::Weekly => Some(DayTime {
                    hour: hour.value() as u8,
                    minute: minute.value() as u8,
                    weekday: weekday.selected() as u8,
                }),
                _ => None,
            };
            (s, at)
        })
    };
    (group, read)
}

/// Build an endpoint from the selected combo option and a path string.
pub(crate) fn endpoint_from(options: &[Option<String>], selected: u32, path: &str) -> Endpoint {
    let path = path.trim().to_string();
    match options.get(selected as usize).and_then(|o| o.clone()) {
        Some(remote) => Endpoint::remote(remote, path),
        None => Endpoint::local(path),
    }
}

/// The combo index matching an endpoint's remote (0 = this computer).
pub(crate) fn combo_index_for(options: &[Option<String>], ep: &Endpoint) -> u32 {
    options.iter().position(|o| o == &ep.remote).unwrap_or(0) as u32
}

/// A "more actions" menu button with Edit and Delete items. Returns the button plus the two
/// action buttons and the popover for the caller to wire. Shared by syncs and backups.
pub(crate) fn row_menu() -> (gtk::MenuButton, gtk::Button, gtk::Button, gtk::Popover) {
    let menu = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .valign(gtk::Align::Center)
        .tooltip_text("More actions (edit, delete)")
        .build();
    menu.update_property(&[gtk::accessible::Property::Label("More actions")]);
    menu.add_css_class("flat");
    let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
    b.set_margin_top(4);
    b.set_margin_bottom(4);
    b.set_margin_start(4);
    b.set_margin_end(4);
    let edit = gtk::Button::with_label("Edit");
    edit.add_css_class("flat");
    edit.set_halign(gtk::Align::Fill);
    let del = gtk::Button::with_label("Delete");
    del.add_css_class("flat");
    del.set_halign(gtk::Align::Fill);
    b.append(&edit);
    b.append(&del);
    let pop = gtk::Popover::new();
    pop.set_child(Some(&b));
    menu.set_popover(Some(&pop));
    (menu, edit, del, pop)
}

/// Confirm a deletion, running `on_confirm` only if the user agrees. `noun` is "sync"/"backup".
pub(crate) fn confirm_delete(ui: &Rc<Ui>, name: &str, noun: &str, on_confirm: impl Fn() + 'static) {
    let dialog = adw::AlertDialog::new(
        Some(&format!("Delete {name}?")),
        Some(&format!(
            "This removes the {noun}. It does not delete any of your files."
        )),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("delete", "Delete");
    dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let (ui2, name2) = (ui.clone(), name.to_string());
    dialog.connect_response(None, move |_, resp| {
        if resp == "delete" {
            on_confirm();
            ui2.toast(&format!("Deleted {name2}"));
        }
    });
    dialog.present(Some(&ui.window));
}

/// A local endpoint needs a path; a remote endpoint may point at the whole remote.
fn validate(ep: &Endpoint, side: &str) -> Result<(), String> {
    if ep.remote.is_none() && ep.path.is_empty() {
        return Err(format!("{side}: choose a path on this computer."));
    }
    Ok(())
}

fn progress_text(s: &JobStats) -> String {
    let moved = human_bytes(s.bytes);
    let total = if s.total_bytes > 0 {
        human_bytes(s.total_bytes)
    } else {
        "?".to_string()
    };
    let rate = format!("{}/s", human_bytes(s.speed.max(0.0) as i64));
    match s.eta {
        Some(eta) if eta > 0.0 => format!(
            "{moved} of {total} \u{00b7} {rate} \u{00b7} ETA {}",
            human_secs(eta)
        ),
        _ => format!("{moved} of {total} \u{00b7} {rate}"),
    }
}

pub(crate) fn human_bytes(n: i64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", UNITS[i])
}

pub(crate) fn human_secs(secs: f64) -> String {
    let s = secs as i64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    }
}
