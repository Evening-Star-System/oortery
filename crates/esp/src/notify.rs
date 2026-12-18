//! Failures the user must not miss, even when the window is hidden or in the background.
//!
//! A toast only reaches someone looking at the window. Scheduled and live work runs while the window
//! is hidden or behind other apps, so its failures go out as a desktop notification instead
//! (`GApplication::send_notification`, the GIO way). Each job has one notification id,
//! `failed-<job id>`, so a newer outcome for the same job replaces the older one rather than stacking
//! (GNotification ids replace). Clicking a notification with no default action activates the app,
//! which shows the window again. Every call is also written to Diagnostics at Error level.

use crate::Ui;
use adw::prelude::*;
use gtk::gio;

/// How loud a notice is: a failure (nothing was done) or a warning (done, with something to see).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Failure,
    Warning,
}

/// A job failed: toast when the window is active, else a desktop notification. Always logged.
pub fn failure(ui: &Ui, job_id: &str, title: &str, body: &str) {
    send(ui, job_id, title, body, Kind::Failure);
}

/// A job finished with something the user should see (a backup that could not read some files).
/// Same delivery as `failure`, at normal priority.
pub fn warning(ui: &Ui, job_id: &str, title: &str, body: &str) {
    send(ui, job_id, title, body, Kind::Warning);
}

/// The notification id for a job: one per job, so the newest outcome replaces the last.
pub fn notification_id(job_id: &str) -> String {
    format!("failed-{job_id}")
}

fn send(ui: &Ui, job_id: &str, title: &str, body: &str, kind: Kind) {
    esp_core::diag::error(format!("{title}: {body}"));
    if ui.window.is_active() {
        toast(ui, title, body);
        return;
    }
    let Some(app) = ui.window.application() else {
        // No application to send through (should not happen once the window exists): the user
        // still gets the toast for when they come back.
        toast(ui, title, body);
        return;
    };
    let note = gio::Notification::new(title);
    note.set_body(Some(body));
    note.set_priority(match kind {
        Kind::Failure => gio::NotificationPriority::High,
        Kind::Warning => gio::NotificationPriority::Normal,
    });
    app.send_notification(Some(&notification_id(job_id)), &note);
}

/// A long-lived toast. A short one-line body goes in the toast itself; a longer one (a list of
/// files) is behind a Details button so nothing is cut off.
fn toast(ui: &Ui, title: &str, body: &str) {
    let one_line = !body.contains('\n') && body.chars().count() <= 120;
    let text = if body.is_empty() {
        title.to_string()
    } else if one_line {
        format!("{title}: {body}")
    } else {
        title.to_string()
    };
    let t = adw::Toast::new(&text);
    t.set_timeout(8);
    if !one_line {
        t.set_button_label(Some("Details"));
        let (window, title, body) = (ui.window.clone(), title.to_string(), body.to_string());
        t.connect_button_clicked(move |_| {
            let dialog = adw::AlertDialog::new(Some(&title), Some(&body));
            dialog.add_response("ok", "OK");
            dialog.set_default_response(Some("ok"));
            dialog.present(Some(&window));
        });
    }
    ui.toasts.add_toast(t);
}
