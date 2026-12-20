//! The Backups page: versioned, encrypted restic snapshots to a local folder or any cloud.
//! Running a backup and restoring both happen on worker threads (restic can take a while and
//! touch the network), so the UI shows progress instead of freezing.

use crate::{folder_browser, syncs, Ui};
use adw::prelude::*;
use esp_core::{BackupJob, BackupReport};
use gtk::glib;
use std::rc::Rc;

/// Messages from a running backup worker thread.
enum Msg {
    Progress(f64),
    Verifying,
    Done(Result<BackupReport, String>),
}

/// Run init + backup + verify for `job` on the calling (worker) thread. The error keeps its whole
/// chain ("verifying the backup after it was written: repository integrity check failed: ...").
fn backup_worker<F: FnMut(esp_core::BackupPhase)>(
    job: &BackupJob,
    on: F,
) -> Result<BackupReport, String> {
    esp_core::init_repo(job)
        .and_then(|()| esp_core::run_backup(job, on))
        .map_err(|e| format!("{e:#}"))
}

/// Record and report how a backup ended. `res` is `None` when the worker ended without an answer
/// (it crashed): that is a failed run too, never a silent one. Every outcome gives back the run's
/// slot in `active_backups`. A partial backup (some files could not be read) counts as a run and
/// as protection, but is shown as a warning with the unreadable files, never as a clean success;
/// Diagnostics gets every one of them.
fn finish_backup(ui: &Rc<Ui>, job_id: &str, name: &str, res: Option<Result<BackupReport, String>>) {
    ui.active_backups
        .set(ui.active_backups.get().saturating_sub(1));
    match res {
        Some(Ok(report)) => {
            // Real success (passed integrity) so the Overview reflects it.
            let _ = esp_core::runlog::record_success("backup", job_id);
            match report.warning() {
                None => {
                    esp_core::runlog::record_outcome("backup", job_id, true);
                    ui.toast(&format!("{name} backed up"));
                }
                Some(headline) => {
                    esp_core::runlog::record_warning("backup", job_id);
                    log_unreadable(name, &report);
                    crate::notify::warning(
                        ui,
                        job_id,
                        &format!("\u{201c}{name}\u{201d}: {headline}"),
                        &report.ui_list().join("\n"),
                    );
                }
            }
        }
        Some(Err(e)) => {
            esp_core::runlog::record_outcome("backup", job_id, false);
            crate::notify::failure(
                ui,
                job_id,
                &format!("Backup \u{201c}{name}\u{201d} failed"),
                &e,
            );
        }
        None => {
            esp_core::runlog::record_outcome("backup", job_id, false);
            crate::notify::failure(
                ui,
                job_id,
                &format!("Backup \u{201c}{name}\u{201d} did not finish"),
                "The backup stopped unexpectedly before it could report. Nothing was marked as backed up.",
            );
        }
    }
    refresh_if_idle(ui);
}

/// Every file a partial backup could not read, into Diagnostics. Packed several to an entry (each
/// entry is capped in length), so a long list stays whole without one entry per file.
fn log_unreadable(name: &str, report: &BackupReport) {
    let mut chunk = String::new();
    for line in report.diag_lines() {
        if !chunk.is_empty() && chunk.len() + line.len() > 900 {
            esp_core::diag::error(format!("backup '{name}': {chunk}"));
            chunk.clear();
        }
        if !chunk.is_empty() {
            chunk.push_str("; ");
        }
        chunk.push_str(&line);
    }
    if !chunk.is_empty() {
        esp_core::diag::error(format!("backup '{name}': {chunk}"));
    }
}

/// Build the Backups page. Returns the page, the job list, and the "New backup" button.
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
    let heading = gtk::Label::new(Some("Backups"));
    heading.add_css_class("title-4");
    heading.set_xalign(0.0);
    let sub = gtk::Label::new(Some(
        "Encrypted, versioned snapshots to restore from. Best for recovering lost or changed files.",
    ));
    sub.add_css_class("dim");
    sub.set_xalign(0.0);
    sub.set_wrap(true);
    titles.append(&crate::help::heading(&heading, &crate::help::BACKUPS));
    titles.append(&sub);
    let new_btn = gtk::Button::builder()
        .label("New backup")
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

/// Rebuild the backups list from the saved jobs.
pub fn refresh(ui: &Rc<Ui>) {
    while let Some(child) = ui.backups_list.first_child() {
        ui.backups_list.remove(&child);
    }
    let jobs = esp_core::load_backups().unwrap_or_default();
    crate::update_overview(ui);
    if esp_core::restic_path().is_none() {
        let row = adw::ActionRow::builder()
            .title("Backups are not available in this build")
            .subtitle(
                "The backup engine is missing. Reinstall Oortery from a full build; if it keeps \
                 happening, open the menu and copy Diagnostics so we can help.",
            )
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
        ui.backups_list.append(&row);
        return;
    }
    if jobs.is_empty() {
        let row = adw::ActionRow::builder()
            .title("No backups yet")
            .css_classes(["empty-row"])
            .subtitle("Create a backup to keep versioned, restorable history.")
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("drive-harddisk-symbolic"));
        ui.backups_list.append(&row);
        return;
    }
    for job in jobs {
        ui.backups_list.append(&job_row(ui, job));
    }

    // Headless aid: drive the first backup's Run through the real path once mapped.
    if crate::aid("ESP_BACKUP_AUTORUN").is_some() {
        if let Some(first) = ui.backups_list.first_child() {
            if let Some(btn) = syncs::find_run_button(&first) {
                gtk::glib::timeout_add_local_once(
                    std::time::Duration::from_millis(800),
                    move || {
                        btn.activate();
                    },
                );
            }
        }
    }
}

/// Refresh the Backups list only when no backup is running, so rebuilding the rows (to update a
/// status badge) never re-enables the Run button on a backup that is still running, which would let
/// a second restic run hit the repo lock. Badges for a job still running update once it finishes.
fn refresh_if_idle(ui: &Rc<Ui>) {
    if ui.active_backups.get() == 0 {
        refresh(ui);
    }
}

fn job_row(ui: &Rc<Ui>, job: BackupJob) -> adw::ActionRow {
    let repo = job.repo.display();
    let src = job.sources.first().cloned().unwrap_or_default();
    let base_subtitle = format!("{src} to {repo}");
    let row = adw::ActionRow::builder()
        .title(&job.name)
        .subtitle(&base_subtitle)
        .build();
    row.add_prefix(&gtk::Image::from_icon_name("drive-harddisk-symbolic"));

    // A small badge when the backup runs on a schedule (with the pinned time, if any).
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

    // Durable last-run and last-verify status, so the row still reports health after a toast fades.
    if let Some(o) = esp_core::runlog::last_outcome("backup", &job.id) {
        row.add_suffix(&syncs::status_badge(o, false));
    }
    if let Some(o) = esp_core::runlog::last_outcome("verify", &job.id) {
        row.add_suffix(&syncs::status_badge(o, true));
    }

    let bar = gtk::ProgressBar::new();
    bar.set_valign(gtk::Align::Center);
    bar.set_width_request(150);
    bar.set_visible(false);
    row.add_suffix(&bar);

    // Verify integrity: the research's #1 trust signal. A deliberate action (not auto-run on a
    // slow cloud), it runs restic check off-thread and reports whether the backup is restorable.
    let verify = crate::icon_button("security-high-symbolic", "Verify this backup is intact");
    verify.set_valign(gtk::Align::Center);
    verify.add_css_class("flat");
    row.add_suffix(&verify);
    let (ui_v, job_v) = (ui.clone(), job.clone());
    verify.connect_clicked(move |_| verify_backup(&ui_v, &job_v));

    let snaps = crate::icon_button("document-open-recent-symbolic", "Snapshots and restore");
    snaps.set_valign(gtk::Align::Center);
    snaps.add_css_class("flat");
    row.add_suffix(&snaps);

    let run = crate::icon_button("media-playback-start-symbolic", "Back up now");
    run.set_valign(gtk::Align::Center);
    run.add_css_class("flat");
    row.add_suffix(&run);

    let (ui_s, job_s) = (ui.clone(), job.clone());
    snaps.connect_clicked(move |_| present_snapshots(&ui_s, &job_s));

    // Edit / Delete menu. Delete also removes the repo's password file (not the snapshots).
    let (menu, edit_btn, del_btn, pop) = syncs::row_menu();
    row.add_suffix(&menu);
    {
        let (ui_e, job_e, pop_e) = (ui.clone(), job.clone(), pop.clone());
        edit_btn.connect_clicked(move |_| {
            pop_e.popdown();
            present_new(&ui_e, Some(job_e.clone()));
        });
        let (ui_d, pop_d, id, nm) = (ui.clone(), pop.clone(), job.id.clone(), job.name.clone());
        del_btn.connect_clicked(move |_| {
            pop_d.popdown();
            syncs::confirm_delete(&ui_d, &nm, "backup", {
                let (ui2, id2) = (ui_d.clone(), id.clone());
                move || {
                    let mut jobs = esp_core::load_backups().unwrap_or_default();
                    jobs.retain(|j| j.id != id2);
                    let _ = esp_core::save_backups(&jobs);
                    esp_core::delete_password(&id2);
                    refresh(&ui2);
                }
            });
        });
    }

    let ui_r = ui.clone();
    let row_r = row.clone();
    let bar_r = bar.clone();
    let run_r = run.clone();
    run.connect_clicked(move |_| run_backup(&ui_r, &job, &base_subtitle, &row_r, &bar_r, &run_r));
    row
}

/// Run a backup on a worker thread, streaming restic's progress into the row.
fn run_backup(
    ui: &Rc<Ui>,
    job: &BackupJob,
    base_subtitle: &str,
    row: &adw::ActionRow,
    bar: &gtk::ProgressBar,
    run: &gtk::Button,
) {
    run.set_sensitive(false);
    bar.set_visible(true);
    bar.set_fraction(0.0);
    row.set_subtitle("Backing up...");
    ui.active_backups.set(ui.active_backups.get() + 1);

    let (tx, rx) = async_channel::unbounded::<Msg>();
    let job_t = job.clone();
    std::thread::spawn(move || {
        let txp = tx.clone();
        let res = backup_worker(&job_t, |phase| {
            let _ = txp.send_blocking(match phase {
                esp_core::BackupPhase::Backing(p) => Msg::Progress(p),
                esp_core::BackupPhase::Verifying => Msg::Verifying,
            });
        });
        let _ = tx.send_blocking(Msg::Done(res));
    });

    let (ui_p, row_p, bar_p, run_p) = (ui.clone(), row.clone(), bar.clone(), run.clone());
    let base = base_subtitle.to_string();
    let name = job.name.clone();
    let job_id = job.id.clone();
    glib::spawn_future_local(async move {
        let mut outcome = None;
        while let Ok(msg) = rx.recv().await {
            match msg {
                Msg::Progress(p) => bar_p.set_fraction(p),
                Msg::Verifying => {
                    // Honest state: the backup is written but not yet trustworthy. Show the
                    // integrity step rather than a premature 100%.
                    bar_p.set_fraction(1.0);
                    row_p.set_subtitle("Verifying integrity...");
                }
                Msg::Done(res) => {
                    outcome = Some(res);
                    break;
                }
            }
        }
        // Reached with no Done too, when the worker ended without answering.
        run_p.set_sensitive(true);
        bar_p.set_visible(false);
        row_p.set_subtitle(&base);
        finish_backup(&ui_p, &job_id, &name, outcome);
    });
}

/// Check a backup's repository integrity off the UI thread (restic check), reporting whether
/// the backup is intact and restorable. This is the peace-of-mind signal: a backup you have
/// not verified is, as the research puts it, no better than no backup.
fn verify_backup(ui: &Rc<Ui>, job: &BackupJob) {
    ui.toast(&format!("Verifying \u{201c}{}\u{201d}\u{2026}", job.name));
    let (tx, rx) = async_channel::bounded(1);
    let job_t = job.clone();
    std::thread::spawn(move || {
        let _ = tx.send_blocking(esp_core::check_repo(&job_t).map_err(|e| e.to_string()));
    });
    let (ui_p, name, job_id) = (ui.clone(), job.name.clone(), job.id.clone());
    glib::spawn_future_local(async move {
        if let Ok(res) = rx.recv().await {
            esp_core::runlog::record_outcome("verify", &job_id, res.is_ok());
            match res {
                Ok(()) => ui_p.toast(&format!("\u{201c}{name}\u{201d} is intact and restorable")),
                Err(e) => ui_p.toast(&format!(
                    "\u{201c}{name}\u{201d} integrity check FAILED: {e}"
                )),
            }
            refresh_if_idle(&ui_p);
        }
    });
}

/// Run a backup from the scheduler, with no row to drive. A failure or a partial backup reaches
/// the user even with the window hidden (`notify`); every outcome, including a worker that ended
/// without answering, is recorded and gives back its `active_backups` slot.
pub(crate) fn run_detached(ui: &Rc<Ui>, job: &BackupJob) {
    ui.toast(&format!("Scheduled backup '{}' started", job.name));
    ui.active_backups.set(ui.active_backups.get() + 1);
    let (tx, rx) = async_channel::bounded::<Result<BackupReport, String>>(1);
    let job_t = job.clone();
    std::thread::spawn(move || {
        let _ = tx.send_blocking(backup_worker(&job_t, |_| {}));
    });
    let (ui_p, name, job_id) = (ui.clone(), job.name.clone(), job.id.clone());
    glib::spawn_future_local(async move {
        // `Err` here means the worker ended without an answer: finish_backup reports it.
        let outcome = rx.recv().await.ok();
        finish_backup(&ui_p, &job_id, &name, outcome);
    });
}

/// A dialog listing the repo's snapshots, each with a Restore action.
fn present_snapshots(ui: &Rc<Ui>, job: &BackupJob) {
    let dialog = adw::Dialog::builder()
        .title("Snapshots")
        .content_width(520)
        .content_height(520)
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

    // Load snapshots off the UI thread (listing a cloud repo hits the network).
    let (tx, rx) = async_channel::bounded(1);
    let job_t = job.clone();
    std::thread::spawn(move || {
        let _ = tx.send_blocking(esp_core::list_snapshots(&job_t).map_err(|e| e.to_string()));
    });
    let (ui_c, job_c, list_c, spinner_c) = (ui.clone(), job.clone(), list.clone(), spinner.clone());
    glib::spawn_future_local(async move {
        let res = rx.recv().await;
        spinner_c.set_visible(false);
        match res {
            Ok(Ok(snaps)) if !snaps.is_empty() => {
                for s in snaps {
                    // Lead with a clean date and time ("2026-11-22 14:02"), not the raw ISO string
                    // with its "T"; the hex id becomes a secondary "restore point" caption rather
                    // than the headline, which meant nothing to a normal user.
                    let when = s.time.get(..16).unwrap_or(&s.time).replace('T', " at ");
                    let row = adw::ActionRow::builder()
                        .title(&when)
                        .subtitle(format!("Restore point {}", s.short_id))
                        .build();
                    row.add_prefix(&gtk::Image::from_icon_name("document-open-recent-symbolic"));
                    let restore = gtk::Button::with_label("Restore");
                    restore.set_valign(gtk::Align::Center);
                    let (ui_b, job_b, id) = (ui_c.clone(), job_c.clone(), s.id.clone());
                    restore.connect_clicked(move |_| restore_snapshot(&ui_b, &job_b, &id));
                    row.add_suffix(&restore);
                    list_c.append(&row);
                }
            }
            Ok(Ok(_)) => {
                let row = adw::ActionRow::builder()
                    .title("No snapshots yet")
                    .subtitle("Run this backup to create the first one.")
                    .build();
                list_c.append(&row);
            }
            Ok(Err(e)) => ui_c.toast(&format!("Could not list snapshots: {e}")),
            Err(_) => {}
        }
    });

    dialog.present(Some(&ui.window));
}

/// Confirm, then restore the snapshot into a fresh `~/Oortery/Restore-<id>` folder on a worker
/// thread. Restoring into a dedicated new folder (never the filesystem root, never in place) means
/// a restore can only ADD files; it cannot overwrite the user's live data by a mis-click.
fn restore_snapshot(ui: &Rc<Ui>, job: &BackupJob, snapshot_id: &str) {
    let home = esp_core::home_dir()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/tmp".to_string());
    let short = snapshot_id.get(..8).unwrap_or(snapshot_id);
    let target = format!("{home}/Oortery/Restore-{short}");

    let dialog = adw::AlertDialog::new(
        Some("Restore this snapshot?"),
        Some(&format!(
            "Oortery will restore the files into a new folder:\n\n{target}\n\nYour existing files are not touched. If that folder already holds a restore, matching files in it may be overwritten."
        )),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("restore", "Restore");
    dialog.set_response_appearance("restore", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("restore"));
    dialog.set_close_response("cancel");

    let (ui2, job2, id, target2) = (
        ui.clone(),
        job.clone(),
        snapshot_id.to_string(),
        target.clone(),
    );
    dialog.connect_response(None, move |_, resp| {
        if resp != "restore" {
            return;
        }
        let (tx, rx) = async_channel::bounded(1);
        let (job_t, id_t, target_t) = (job2.clone(), id.clone(), target2.clone());
        std::thread::spawn(move || {
            let _ = std::fs::create_dir_all(&target_t);
            let _ = tx.send_blocking(
                esp_core::restore(&job_t, &id_t, &target_t).map_err(|e| e.to_string()),
            );
        });
        let (ui_c, target_c) = (ui2.clone(), target2.clone());
        glib::spawn_future_local(async move {
            match rx.recv().await {
                Ok(Ok(())) => ui_c.toast(&format!("Restored to {target_c}")),
                Ok(Err(e)) => ui_c.toast(&format!("Restore failed: {e}")),
                Err(_) => {}
            }
        });
    });
    dialog.present(Some(&ui.window));
}

/// The new-backup dialog: name, a source folder, a repo location, and a password.
pub fn present_new(ui: &Rc<Ui>, edit: Option<BackupJob>) {
    let remotes = esp_core::list_remotes().unwrap_or_default();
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
            "Edit backup"
        } else {
            "New backup"
        })
        .content_width(560)
        .content_height(640)
        .build();
    let prefs = adw::PreferencesPage::new();

    let gname = adw::PreferencesGroup::builder().title("Backup").build();
    let name_row = adw::EntryRow::builder().title("Name").build();
    gname.add(&name_row);
    prefs.add(&gname);

    // Source: a local folder to protect.
    let gsrc = adw::PreferencesGroup::builder()
        .title("Source")
        .description("The folder on this computer to back up.")
        .build();
    let src_path = adw::EntryRow::builder().title("Folder").build();
    let src_browse = crate::icon_button("folder-open-symbolic", "Browse folders");
    src_browse.set_valign(gtk::Align::Center);
    src_browse.add_css_class("flat");
    src_path.add_suffix(&src_browse);
    gsrc.add(&src_path);
    prefs.add(&gsrc);
    let (ui_sb, src_path_b) = (ui.clone(), src_path.clone());
    src_browse.connect_clicked(move |_| {
        let cur = src_path_b.text().to_string();
        let start = if cur.is_empty() {
            folder_browser::local_default_start()
        } else {
            cur.trim_start_matches('/').to_string()
        };
        let p = src_path_b.clone();
        let on_pick: Rc<dyn Fn(String)> = Rc::new(move |sub| p.set_text(&format!("/{sub}")));
        folder_browser::present(&ui_sb, "/".to_string(), start, on_pick);
    });

    // Repo: where the encrypted snapshots live (local or a cloud).
    let grepo = adw::PreferencesGroup::builder()
        .title("Where to store it")
        .description("Where the encrypted snapshots are kept (this computer or a cloud).")
        .build();
    let (repo_combo, repo_path, repo_browse) = syncs::endpoint_rows(&label_refs);
    grepo.add(&repo_combo);
    grepo.add(&repo_path);
    prefs.add(&grepo);
    syncs::wire_browse(ui, options.clone(), &repo_combo, &repo_path, &repo_browse);

    // Skip files: build trees and caches so a huge folder does not bloat the repo.
    let gexcl = adw::PreferencesGroup::builder()
        .title("Skip these files (optional)")
        .description("Files to leave out, comma-separated. For example: photo cache, *.tmp, .git")
        .build();
    let excl_row = adw::EntryRow::builder().title("Patterns").build();
    gexcl.add(&excl_row);
    prefs.add(&gexcl);

    let gpw = adw::PreferencesGroup::builder()
        .title("Password")
        .description(
            "Encrypts the backup. There is no reset and no recovery: if this password is lost or \
             mistyped, the backup can never be read again. Use Suggest a strong password and Save a \
             recovery sheet below to keep it safe.",
        )
        .build();
    let pw_row = adw::PasswordEntryRow::builder().title("Password").build();
    let pw_confirm = adw::PasswordEntryRow::builder()
        .title("Confirm password")
        .build();
    let pw_ack = gtk::CheckButton::with_label("I have saved this password somewhere safe");
    pw_ack.set_margin_top(6);
    gpw.add(&pw_row);
    gpw.add(&pw_confirm);
    gpw.add(&pw_ack);

    // Pair the (correct, scary) warning with concrete safe actions: generate a strong password, and
    // write a durable recovery sheet, so a zero-knowledge backup never becomes its own data-loss trap.
    let suggest = gtk::Button::with_label("Suggest a strong password");
    suggest.add_css_class("flat");
    let save_sheet = gtk::Button::with_label("Save a recovery sheet");
    save_sheet.add_css_class("flat");
    let pw_btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    pw_btns.set_margin_top(6);
    pw_btns.append(&suggest);
    pw_btns.append(&save_sheet);
    gpw.add(&pw_btns);
    let suggested_label = gtk::Label::new(None);
    suggested_label.add_css_class("dim");
    suggested_label.set_wrap(true);
    suggested_label.set_xalign(0.0);
    suggested_label.set_selectable(true);
    suggested_label.set_visible(false);
    suggested_label.set_margin_top(4);
    gpw.add(&suggested_label);
    prefs.add(&gpw);

    // Suggest: generate a strong key, fill both fields, and reveal it so the user can record it.
    {
        let (pw_r, pw_c, lbl) = (pw_row.clone(), pw_confirm.clone(), suggested_label.clone());
        suggest.connect_clicked(move |_| {
            let key = esp_core::secret::generate_recovery_key();
            pw_r.set_text(&key);
            pw_c.set_text(&key);
            lbl.set_text(&format!(
                "Suggested password: {key}\nWrite it down, or use Save a recovery sheet. It is shown \
                 only here."
            ));
            lbl.set_visible(true);
        });
    }
    // Save a recovery sheet: a human-readable file with the backup name, where it is stored, and the
    // password, to the user's Downloads folder.
    {
        let (ui_s, pw_r, name_r, opts_s, repo_c, repo_p) = (
            ui.clone(),
            pw_row.clone(),
            name_row.clone(),
            options.clone(),
            repo_combo.clone(),
            repo_path.clone(),
        );
        save_sheet.connect_clicked(move |_| {
            let pw = pw_r.text().to_string();
            if pw.is_empty() {
                ui_s.toast("Enter or suggest a password first, then save the sheet.");
                return;
            }
            let name = name_r.text().to_string();
            let repo = syncs::endpoint_from(&opts_s, repo_c.selected(), &repo_p.text()).display();
            match esp_core::write_recovery_sheet(&name, &repo, &pw) {
                Ok(path) => ui_s.toast(&format!("Recovery sheet saved to {}", path.display())),
                Err(e) => ui_s.toast(&format!("Could not save the sheet: {e}")),
            }
        });
    }

    // When: back up on its own, on a schedule (while Oortery is open), optionally at a chosen time.
    let (init_sched, init_at) = edit
        .as_ref()
        .map(|j| (j.schedule, j.at))
        .unwrap_or((esp_core::Schedule::Manual, None));
    let (gwhen, sched_read) = syncs::schedule_picker(init_sched, init_at, false);
    prefs.add(&gwhen);

    // Prefill when editing an existing backup (the password stays in its file, not shown).
    if let Some(j) = &edit {
        name_row.set_text(&j.name);
        src_path.set_text(j.sources.first().map(|s| s.as_str()).unwrap_or(""));
        repo_combo.set_selected(syncs::combo_index_for(&options, &j.repo));
        repo_path.set_text(&j.repo.path);
        excl_row.set_text(&j.excludes.join(", "));
        pw_row.set_title("Password (leave blank to keep the current one)");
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
    let prev_last_run = edit.as_ref().and_then(|j| j.last_run);
    create.connect_clicked(move |_| {
        let name = name_row.text().trim().to_string();
        if name.is_empty() {
            ui2.toast("Give the backup a name.");
            return;
        }
        let source = src_path.text().trim().to_string();
        if source.is_empty() {
            ui2.toast("Choose a source folder.");
            return;
        }
        let password = pw_row.text().to_string();
        if password.is_empty() && edit_id.is_none() {
            ui2.toast("Set a password to encrypt the repository.");
            return;
        }
        // A mistyped encryption password is unrecoverable, so require it entered twice, and (for a
        // new repo) an explicit acknowledgement that it has been saved. On edit, a blank password
        // keeps the existing one, so these only apply when a password is actually set.
        if !password.is_empty() {
            if pw_confirm.text().as_str() != password {
                ui2.toast("The two passwords do not match.");
                return;
            }
            if edit_id.is_none() && !pw_ack.is_active() {
                ui2.toast("Please confirm you have saved the password; it cannot be recovered.");
                return;
            }
        }
        let repo = syncs::endpoint_from(&options, repo_combo.selected(), &repo_path.text());
        if repo.remote.is_none() && repo.path.is_empty() {
            ui2.toast("Choose where the repository lives.");
            return;
        }

        let mut jobs = esp_core::load_backups().unwrap_or_default();
        let id = match &edit_id {
            Some(id) => id.clone(),
            None => {
                let base = esp_core::slug_id(&name, &[]);
                let mut id = base.clone();
                let mut n = 2;
                while jobs.iter().any(|j| j.id == id) {
                    id = format!("{base}-{n}");
                    n += 1;
                }
                id
            }
        };
        // Only (re)write the password when one was entered; blank on edit keeps the current.
        if !password.is_empty() {
            if let Err(e) = esp_core::save_password(&id, &password) {
                ui2.toast(&format!("Could not save the password: {e}"));
                return;
            }
        }
        let excludes = excl_row
            .text()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let (schedule, at) = sched_read();
        let new_job = BackupJob {
            id: id.clone(),
            name: name.clone(),
            sources: vec![source],
            repo,
            excludes,
            schedule,
            last_run: prev_last_run,
            at,
            // Editing keeps whatever retention the job had (none for backups made here so far).
            retention: jobs
                .iter()
                .find(|j| j.id == id)
                .and_then(|j| j.retention.clone()),
        };
        match jobs.iter().position(|j| j.id == id) {
            Some(pos) => jobs[pos] = new_job,
            None => jobs.push(new_job),
        }
        match esp_core::save_backups(&jobs) {
            Ok(()) => {
                dlg2.close();
                refresh(&ui2);
                ui2.toast(&format!(
                    "Saved {name}. Back it up to create the first snapshot."
                ));
                crate::prefs::nudge_run_on_time(&ui2, schedule);
            }
            Err(e) => ui2.toast(&format!("Could not save: {e}")),
        }
    });

    dialog.present(Some(&ui.window));
}
