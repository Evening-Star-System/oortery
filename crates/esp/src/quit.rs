//! Quitting without throwing work away.
//!
//! Files saved into a mounted folder upload in the background, and rclone cancels those uploads
//! when it stops: they start over from zero next time. So every way out of the app (the menu, the
//! tray, the close button when background mode is off) comes through `request`, which asks the
//! engine what is still pending. Nothing pending: quit. Otherwise the user chooses between finishing
//! in the background and quitting now, told plainly what quitting now costs. A check that fails is
//! reported as "could not check", never treated as "nothing pending".

use crate::{syncs, Ui};
use adw::prelude::*;
use esp_core::pending::{check_mounts, PendingWork};
use gtk::{gio, glib};
use std::rc::Rc;
use std::time::Duration;

/// How often to look again while finishing in the background.
const WATCH_EVERY: Duration = Duration::from_secs(5);

/// The one way to quit. Safe to call repeatedly: a second call while the dialog is up does nothing,
/// and a call while finishing in the background re-opens the dialog so "Quit Now" is always reachable.
pub fn request(ui: &Rc<Ui>) {
    if ui.quit_dialog_open.get() || ui.shutting_down.get() {
        return;
    }
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        let work = gather(&ui).await;
        if work.is_empty() {
            finish(&ui);
        } else {
            ask(&ui, &work);
        }
    });
}

/// Check every mount and upload server off the UI thread, and count running syncs and backups.
async fn gather(ui: &Rc<Ui>) -> PendingWork {
    let running_jobs = ui.active_syncs.get() + ui.active_backups.get();
    let port = ui.rcd.borrow().as_ref().map(|r| r.port());
    let mounts = match port {
        None => Vec::new(),
        Some(port) => {
            let (tx, rx) = async_channel::bounded(1);
            std::thread::spawn(move || {
                // Mounts, plus servers rclone runs to finish uploads for folders that are not mounted.
                let all = check_mounts(port).and_then(|mut m| {
                    m.extend(esp_core::session::check_serves(port)?);
                    Ok(m)
                });
                let _ = tx.send_blocking(all);
            });
            match rx.recv().await {
                Ok(Ok(m)) => m,
                // The daemon cannot be reached at all: its mounts and uploads are already gone, so
                // there is nothing left to wait for. Say so in the log.
                Ok(Err(e)) => {
                    esp_core::diag::error(format!("Quit: could not reach the engine: {e}"));
                    Vec::new()
                }
                Err(_) => Vec::new(),
            }
        }
    };
    PendingWork {
        mounts,
        running_jobs,
    }
}

fn body(work: &PendingWork) -> String {
    let mut text = work.lines(syncs::human_bytes).join("\n");
    text.push_str(
        "\n\nIf you quit now, unfinished uploads start over from the beginning next time.",
    );
    if !esp_core::pref_bool(esp_core::KEEP_BACKGROUND) {
        text.push_str(
            "\n\nFinish in Background hides Oortery and closes it once everything is done. \
             Open Oortery again to check progress.",
        );
    }
    text
}

fn ask(ui: &Rc<Ui>, work: &PendingWork) {
    esp_core::diag::info(format!(
        "Quit asked while busy: {}",
        work.lines(syncs::human_bytes).join(" ")
    ));
    let dialog = adw::AlertDialog::new(Some("Still uploading"), Some(&body(work)));
    dialog.add_response("quit", "Quit Now");
    dialog.add_response("finish", "Finish in Background");
    dialog.set_response_appearance("quit", adw::ResponseAppearance::Destructive);
    dialog.set_response_appearance("finish", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("finish"));
    // Escape or closing the dialog changes nothing: the app keeps running as it was.
    dialog.set_close_response("cancel");
    ui.quit_dialog_open.set(true);
    let ui_r = ui.clone();
    dialog.connect_response(None, move |_, response| {
        ui_r.quit_dialog_open.set(false);
        match response {
            "quit" => {
                esp_core::diag::info("Quit Now chosen with work pending");
                finish(&ui_r);
            }
            "finish" => finish_in_background(&ui_r),
            _ => {}
        }
    });
    ui.window.set_visible(true);
    dialog.present(Some(&ui.window));
}

/// Hide the window and keep going. With background mode off, quit by ourselves once nothing is
/// pending; with it on, just keep running as usual.
fn finish_in_background(ui: &Rc<Ui>) {
    let quit_when_done = !esp_core::pref_bool(esp_core::KEEP_BACKGROUND);
    ui.quit_waiting.set(quit_when_done);
    ui.window.set_visible(false);
    esp_core::diag::info(if quit_when_done {
        "Finishing uploads in the background; Oortery will close when they are done"
    } else {
        "Finishing uploads in the background"
    });
    watch(ui);
}

/// While anything is pending: hold off logout (with a reason the desktop shows) and look again every
/// few seconds. When it drains, release the hold and, if the user asked to quit, quit. Starts at most
/// one watcher.
pub fn watch(ui: &Rc<Ui>) {
    if ui.watching.replace(true) {
        return;
    }
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        loop {
            if ui.shutting_down.get() {
                break;
            }
            let work = gather(&ui).await;
            if work.is_empty() {
                release_inhibit(&ui);
                if ui.quit_waiting.get() {
                    esp_core::diag::info("All uploads finished; closing as asked");
                    ui.watching.set(false);
                    finish(&ui);
                    return;
                }
                break;
            }
            hold_inhibit(&ui, &work);
            glib::timeout_future(WATCH_EVERY).await;
        }
        ui.watching.set(false);
    });
}

fn hold_inhibit(ui: &Rc<Ui>, work: &PendingWork) {
    if ui.inhibit_cookie.get().is_some() {
        return;
    }
    let Some(app) = ui.window.application() else {
        return;
    };
    let names: Vec<String> = work
        .mounts
        .iter()
        .filter(|m| !m.is_idle())
        .map(|m| m.name().to_string())
        .collect();
    let reason = if names.is_empty() {
        "A sync or backup is still running".to_string()
    } else {
        format!("Uploads to {} are still in progress", names.join(", "))
    };
    let cookie = app.inhibit(
        Some(&ui.window),
        gtk::ApplicationInhibitFlags::LOGOUT,
        Some(&reason),
    );
    if cookie != 0 {
        ui.inhibit_cookie.set(Some(cookie));
    }
}

fn release_inhibit(ui: &Rc<Ui>) {
    if let (Some(cookie), Some(app)) = (ui.inhibit_cookie.take(), ui.window.application()) {
        app.uninhibit(cookie);
    }
}

/// Really quit: no new daemon may start, the window goes away at once, and the engine is stopped the
/// graceful way on a worker thread (so rclone unmounts, and any busy mount it could not unmount is
/// detached), then the app exits.
pub fn finish(ui: &Rc<Ui>) {
    if ui.shutting_down.replace(true) {
        return;
    }
    release_inhibit(ui);
    esp_core::desktop::prune_places();
    ui.window.set_visible(false);
    let port = ui.rcd.borrow().as_ref().map(|r| r.port());
    let stopper = ui.rcd.borrow().as_ref().and_then(|r| r.stopper());
    let app = ui.window.application();
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        // While the engine still answers: record what rclone reports, have it unmount and stop its
        // servers, and decide whether the next start uses Oortery's own cache root.
        if let (Some(port), true) = (port, stopper.is_some()) {
            let report = esp_core::session::close(port);
            match (&report.switched_to, report.held_by.is_empty()) {
                (Some(root), _) => esp_core::diag::info(format!(
                    "Nothing is waiting to upload: the next start keeps the upload cache in {}",
                    root.display()
                )),
                (None, false) => esp_core::diag::info(format!(
                    "The upload cache stays where it is for now: {}",
                    report.held_by.join("; ")
                )),
                (None, true) => {}
            }
        }
        let detached = stopper.map(|s| s.run(Duration::from_secs(10))).unwrap_or(0);
        // An orderly exit (also after Quit Now): the next start trusts what this session recorded.
        esp_core::session::end();
        let _ = tx.send_blocking(detached);
    });
    glib::spawn_future_local(async move {
        if let Ok(detached) = rx.recv().await {
            if detached > 0 {
                esp_core::diag::info(format!(
                    "Detached {detached} busy mount(s) the engine could not unmount"
                ));
            }
        }
        if let Some(app) = app {
            app.quit();
        }
    });
}

/// After a mount comes up with `resumed` uploads rclone re-queued from last session: say so (a toast,
/// or a desktop notification when the window is hidden) and watch them, holding off logout.
pub fn notice_resumed(ui: &Rc<Ui>, name: &str, resumed: usize) {
    if resumed == 0 {
        return;
    }
    // Once per remote per session: a serve-check that found them and the mount that then shares its
    // VFS report the same uploads.
    thread_local! {
        static NOTICED: std::cell::RefCell<std::collections::HashSet<String>> =
            Default::default();
    }
    if !NOTICED.with(|n| n.borrow_mut().insert(name.to_string())) {
        watch(ui);
        return;
    }
    let msg = format!(
        "Finishing {resumed} upload{} to {name} that did not finish last time",
        if resumed == 1 { "" } else { "s" }
    );
    if ui.window.is_visible() {
        ui.toast(&msg);
    } else {
        esp_core::diag::info(&msg);
        if let Some(app) = ui.window.application() {
            let note = gio::Notification::new("Oortery");
            note.set_body(Some(&msg));
            app.send_notification(Some("resuming-uploads"), &note);
        }
    }
    watch(ui);
}
