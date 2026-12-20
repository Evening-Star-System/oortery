//! The Mounts page: make a connected cloud appear as a folder on this computer. Each remote
//! gets a Mount / Unmount toggle driven by the shared rcd daemon (the same one that runs
//! syncs). Mounts live for the app session; the default mountpoint is `$HOME/Oortery/<remote>`.

use crate::Ui;
use adw::prelude::*;
use esp_core::pending::{MountCheck, Pending};
use gtk::glib;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Build the Mounts page. Returns the page and the list to refresh.
pub fn page() -> (gtk::Widget, gtk::ListBox) {
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(820);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 10);
    col.set_margin_top(24);
    col.set_margin_bottom(24);
    col.set_margin_start(24);
    col.set_margin_end(24);

    let heading = gtk::Label::new(Some("Mounts"));
    heading.add_css_class("title-4");
    heading.set_xalign(0.0);
    let sub = gtk::Label::new(Some(
        "Open a cloud as a folder on this computer, nothing downloaded up front. Best for browsing \
         or opening files on demand.",
    ));
    sub.add_css_class("dim");
    sub.set_xalign(0.0);
    sub.set_wrap(true);
    sub.set_margin_bottom(8);

    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);

    col.append(&crate::help::heading(&heading, &crate::help::MOUNTS));
    col.append(&sub);
    col.append(&list);
    // Clamp(ScrolledWindow(content)): the clamp takes the window width and SHRINKS to it (so content
    // never clips horizontally on a narrow/scaled window), while the scroll inside handles vertical
    // overflow. The reverse nesting let the scroll give the clamp unbounded width, pinning it at 820.
    scroll.set_child(Some(&col));
    clamp.set_child(Some(&scroll));
    (clamp.upcast(), list)
}

/// Re-mount every remote the user left mounted in a previous session, so "stay mounted" survives
/// restarts and logins. Best-effort and quiet: a remote that no longer exists is skipped, one
/// already mounted (e.g. on a second activation) is left alone, and a Tier-D remote that needs
/// re-auth simply does not come back without blocking startup. Call once at startup.
pub fn auto_remount(ui: &Rc<Ui>) {
    // First, clear any dead mounts a prior crash or force-quit left under our root (the file manager
    // shows those as "location cannot be displayed"). At startup this process has mounted nothing, so
    // anything still mounted under ~/Oortery is stale. Bookmarks for them are pruned separately.
    let root =
        PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())).join("Oortery");
    let cleared = esp_core::clear_orphaned_mounts(&root);
    if cleared > 0 {
        esp_core::diag::info(format!(
            "Cleared {cleared} stale mount(s) from a previous session"
        ));
    }

    let remembered = esp_core::mountkeep::remembered();
    if remembered.is_empty() {
        return;
    }
    let existing = esp_core::list_remotes().unwrap_or_default();
    let port = ui.rcd.borrow().as_ref().map(|rcd| rcd.port());
    for name in remembered {
        let point = point_for(&name);
        // Skip a remote already mounted (a second activation): ask the OS, not the daemon registry,
        // so a stale listmounts entry does not make us re-mount a live point ("is not empty").
        let already = port.is_some_and(|p| esp_core::is_mounted(p, Path::new(&point)));
        if existing.iter().any(|r| r.name == name) && !already {
            mount(ui, &name);
        }
    }
}

/// The default mountpoint for a remote: `$HOME/Oortery/<remote>`.
fn point_for(name: &str) -> String {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
        .join("Oortery")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// Rebuild the list: a row per remote with its current mount state and a toggle.
pub fn refresh(ui: &Rc<Ui>) {
    while let Some(child) = ui.mounts_list.first_child() {
        ui.mounts_list.remove(&child);
    }
    let remotes = esp_core::list_remotes().unwrap_or_default();
    if remotes.is_empty() {
        let row = adw::ActionRow::builder()
            .title("No remotes to mount")
            .css_classes(["empty-row"])
            .subtitle("Connect a cloud first, then mount it here.")
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("folder-symbolic"));
        ui.mounts_list.append(&row);
        return;
    }

    // Which of our default mountpoints are live right now (daemon may not be running yet). Asks the
    // OS what is actually mounted (canonical path compare), not the daemon's registry, so a lazily
    // detached mount reads as unmounted and a symlinked HOME does not hide a live one.
    let points: Vec<PathBuf> = remotes
        .iter()
        .map(|r| PathBuf::from(point_for(&r.name)))
        .collect();
    let mounted = ui
        .rcd
        .borrow()
        .as_ref()
        .map(|rcd| esp_core::mounted_among(rcd.port(), &points))
        .unwrap_or_default();

    for r in &remotes {
        let point = point_for(&r.name);
        let is_mounted = mounted.contains(Path::new(&point));

        let row = adw::ActionRow::builder()
            .title(&r.name)
            .subtitle(if is_mounted {
                point.clone()
            } else {
                esp_core::backend_label(&r.backend).to_string()
            })
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("folder-symbolic"));

        let btn = gtk::Button::with_label(if is_mounted { "Unmount" } else { "Mount" });
        btn.set_valign(gtk::Align::Center);
        if is_mounted {
            btn.add_css_class("destructive-action");
        } else {
            btn.add_css_class("suggested-action");
        }
        let ui2 = ui.clone();
        let name = r.name.clone();
        btn.connect_clicked(move |_| {
            if is_mounted {
                unmount(&ui2, &name);
            } else {
                mount(&ui2, &name);
            }
        });
        row.add_suffix(&btn);
        ui.mounts_list.append(&row);
    }

    // Headless aid: click the first Mount/Unmount toggle once the page maps.
    if crate::aid("ESP_MOUNT_AUTORUN").is_some() {
        if let Some(first) = ui.mounts_list.first_child() {
            if let Some(btn) = first_button(&first) {
                glib::timeout_add_local_once(std::time::Duration::from_millis(800), move || {
                    btn.activate();
                });
            }
        }
    }
}

/// The first button found within a row (the Mount/Unmount toggle; used by the headless aid).
fn first_button(root: &gtk::Widget) -> Option<gtk::Button> {
    let mut stack = vec![root.clone()];
    while let Some(w) = stack.pop() {
        if let Ok(btn) = w.clone().downcast::<gtk::Button>() {
            return Some(btn);
        }
        let mut child = w.first_child();
        while let Some(c) = child {
            stack.push(c.clone());
            child = c.next_sibling();
        }
    }
    None
}

fn mount(ui: &Rc<Ui>, name: &str) {
    let rcd = match ui.ensure_rcd() {
        Ok(r) => r,
        Err(e) => {
            ui.fail("Could not start the engine", &format!("{e}"));
            return;
        }
    };
    let point = point_for(name);
    // The mountpoint is prepared inside esp_core::mount (it also clears a stale mount left by an
    // unclean exit), so we do not create it here.
    // Mount on a worker thread: a cloud (e.g. Google Drive) can take seconds to initialise its
    // VFS, and doing that on the UI thread freezes the whole app.
    ui.toast(&format!("Mounting {name}\u{2026}"));
    let (tx, rx) = async_channel::bounded(1);
    // Mount INSIDE the remote's landing root (the bucket) when one is set. Object-store keys are
    // scoped to a single bucket and cannot list the account root, so mounting `name:` shows an empty
    // folder even though the bucket has files. Syncs already do this; mounts must too.
    let fs = esp_core::session::fs_for(name);
    // Keep the fs string for a post-mount cache pre-warm (the mount thread consumes its own copy).
    let fs_warm = fs.clone();
    let (port, fs, point_t) = (rcd.port(), fs, point.clone());
    std::thread::spawn(move || {
        let res = mount_sharing_serves(port, &fs, &point_t);
        let _ = tx.send_blocking(res);
    });
    let (ui_c, name_c, point_c) = (ui.clone(), name.to_string(), point);
    glib::spawn_future_local(async move {
        match rx.recv().await {
            Ok(Ok(resumed)) => {
                // Let the daemon register the mount before we re-query listmounts, so the row
                // flips to "Unmount" on the first refresh.
                glib::timeout_future(std::time::Duration::from_millis(500)).await;
                // Make it show up in the file manager sidebar, like a plugged-in drive.
                esp_core::desktop::add_place(&point_c, &name_c);
                // Remember it so it comes back on the next launch / at login.
                let _ = esp_core::mountkeep::remember(&name_c);
                refresh(&ui_c);
                ui_c.toast(&format!("Mounted {name_c} at {point_c}"));
                // Uploads that did not finish last session are back in the queue: say so.
                crate::quit::notice_resumed(&ui_c, &name_c, resumed);
                // Pre-warm the cache in the background: a big folder on a slow backend (Internxt) can
                // take minutes to list, so do it off the UI thread now, before the user browses, so it
                // is ready instead of a wait. Best-effort and silent; a failure is logged, not toasted.
                let warm_name = name_c.clone();
                std::thread::spawn(move || {
                    if let Err(e) = esp_core::refresh_vfs(port, &fs_warm, "") {
                        esp_core::diag::info(format!(
                            "Cache pre-warm for {warm_name} skipped: {e}"
                        ));
                    }
                });
            }
            Ok(Err(e)) => {
                refresh(&ui_c);
                ui_c.toast(&format!("Could not mount {name_c}: {e}"));
            }
            Err(_) => {}
        }
    });
}

/// Mount `fs` at `point` without ever opening a second VFS on the same cache (rclone's docs: two VFSes
/// on one cache can corrupt data). A serve-check still finishing uploads for the SAME fs is shared:
/// rclone reuses a VFS for the same fs and equal options, and both use the mount tuning. One for an
/// overlapping fs of the same remote must finish first. After mounting, rclone must report exactly one
/// VFS for the fs; then the serve is stopped and its uploads carry on under the mount. Returns how many
/// uploads rclone resumed from an earlier session.
fn mount_sharing_serves(port: u16, fs: &str, point: &str) -> Result<usize, String> {
    use esp_core::pending::{list_serves, serve_check, stop_serve, MountCheck};
    let name = fs.split(':').next().unwrap_or(fs).to_string();
    let serves = list_serves(port).map_err(|e| e.to_string())?;
    let mut same: Option<String> = None;
    for (id, sfs) in serves
        .into_iter()
        .filter(|(_, sfs)| sfs.split(':').next() == Some(name.as_str()))
    {
        if sfs == fs {
            same = Some(id);
            continue;
        }
        // An overlapping folder of the same remote: stop it only when rclone says nothing waits.
        let c = serve_check(port, &sfs, true);
        esp_core::session::record_serve_check(&sfs, &c);
        if c.pending.is_clear() {
            let _ = stop_serve(port, &id);
        } else {
            return Err(format!(
                "Oortery is still finishing earlier uploads to {name}. Connect it again once they are done."
            ));
        }
    }
    esp_core::mount(port, fs, point).map_err(|e| e.to_string())?;
    // Exactly one VFS for this fs: rclone's own lookup errors with "more than one VFS active" otherwise.
    if let Err(e) = esp_core::pending::ask_vfs(port, fs) {
        let msg = format!("{e:#}");
        if msg.contains("more than one VFS") {
            let _ = esp_core::unmount(port, point);
            esp_core::diag::error(format!(
                "Mounting {fs} opened a second copy of its upload cache; undone ({msg})"
            ));
            return Err(format!(
                "{name} could not be connected safely right now. Try again in a minute."
            ));
        }
    }
    if let Some(id) = same {
        let _ = stop_serve(port, &id);
    }
    // Check the upload queue the moment the mount is up: rclone re-queues the previous session's
    // unfinished uploads while mounting, so whatever is queued now is exactly what is being resumed.
    let check = esp_core::pending::check_mount(port, point);
    if let Some(c) = &check {
        esp_core::session::record_checks(std::slice::from_ref(c));
    }
    Ok(match check {
        Some(MountCheck::Known(s)) => s.queued.len(),
        _ => 0,
    })
}

/// Confirm removing a remote, then unmount it first if it is mounted (so the OS file manager updates
/// and no stale mount lingers), delete its connection config, and refresh every page. Removing a
/// remote never deletes the files in the cloud, only the connection here.
pub(crate) fn confirm_remove_remote(ui: &Rc<Ui>, name: &str) {
    let dialog = adw::AlertDialog::new(
        Some(&format!("Remove {name}?")),
        Some(
            "This removes the connection, and unmounts it first if it is mounted. It does not delete \
             any of your files in the cloud.",
        ),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("remove", "Remove");
    dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let (ui2, name2) = (ui.clone(), name.to_string());
    dialog.connect_response(None, move |_, resp| {
        if resp == "remove" {
            remove_now(&ui2, &name2);
        }
    });
    dialog.present(Some(&ui.window));
}

/// Run `f` on a worker thread and wait for its answer without blocking the UI.
async fn on_worker<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(f());
    });
    rx.recv().await.ok()
}

/// rclone's answer for a mounted remote, as a `Pending`.
fn mount_pending(port: u16, point: &str) -> Pending {
    match esp_core::pending::check_mount(port, point) {
        Some(c) => {
            esp_core::session::record_checks(std::slice::from_ref(&c));
            match c {
                MountCheck::Known(s) if s.is_idle() => Pending::Clear,
                MountCheck::Known(s) => Pending::Waiting {
                    files: s.queued.len(),
                    bytes: s.bytes(),
                    writers: s.writers,
                    uploading: s.queued.iter().filter(|f| f.uploading).count(),
                    errored: 0,
                },
                MountCheck::Unknown { why, .. } => Pending::Unknown { why },
            }
        }
        None => Pending::Unknown {
            why: "the engine no longer lists this folder".into(),
        },
    }
}

/// rclone's answer for an unmounted remote: serve-checks of the fs Oortery uses and, when different,
/// the bare `name:` (which covers uploads left under an earlier landing root). One at a time; a check
/// that finds uploads keeps its server up so rclone finishes them.
fn unmounted_pending(port: u16, name: &str) -> Pending {
    let fs = esp_core::session::fs_for(name);
    let bare = format!("{name}:");
    let mut keys = vec![fs.clone()];
    if bare != fs {
        keys.push(bare);
    }
    let mut total: Option<Pending> = None;
    for key in keys {
        let c = esp_core::pending::serve_check(port, &key, true);
        esp_core::session::record_serve_check(&key, &c);
        total = Some(match (total, c.pending) {
            (None, p) => p,
            (Some(Pending::Unknown { why }), _) | (Some(_), Pending::Unknown { why }) => {
                Pending::Unknown { why }
            }
            (Some(Pending::Clear), p) | (Some(p), Pending::Clear) => p,
            (
                Some(Pending::Waiting { files, bytes, .. }),
                Pending::Waiting {
                    files: f2,
                    bytes: b2,
                    ..
                },
            ) => Pending::Waiting {
                files: files + f2,
                bytes: bytes + b2,
                writers: 0,
                uploading: 0,
                errored: 0,
            },
        });
        // Never open the second (overlapping) VFS while the first still has uploads running.
        if !matches!(total, Some(Pending::Clear)) {
            break;
        }
    }
    total.unwrap_or(Pending::Clear)
}

fn waiting_line(files: usize, bytes: i64) -> String {
    format!(
        "{files} file{} ({})",
        if files == 1 { "" } else { "s" },
        crate::syncs::human_bytes(bytes)
    )
}

/// Remove a remote without throwing away anything waiting to upload to it. rclone is asked first
/// (its live mount, or a serve-check when not mounted); only a Clear answer, a Clean unmount, and a
/// second Clear answer lead to deleting the connection. Its cache is then freed by rclone's own
/// eviction, and only in Oortery's own cache root.
fn remove_now(ui: &Rc<Ui>, name: &str) {
    let rcd = match ui.ensure_rcd() {
        Ok(r) => r,
        Err(e) => {
            ui.error(&format!("Could not check {name} for unsent uploads: {e}"));
            return;
        }
    };
    let (ui, name, port) = (ui.clone(), name.to_string(), rcd.port());
    glib::spawn_future_local(async move {
        let point = point_for(&name);
        let mounted = esp_core::is_mounted(port, Path::new(&point));
        let (n, p) = (name.clone(), point.clone());
        let first = on_worker(move || {
            if mounted {
                mount_pending(port, &p)
            } else {
                unmounted_pending(port, &n)
            }
        })
        .await
        .unwrap_or(Pending::Unknown {
            why: "the check did not finish".into(),
        });
        match first {
            Pending::Clear => {}
            Pending::Waiting { files, bytes, .. } => {
                ask_finish_first(&ui, &name, files, bytes, mounted);
                return;
            }
            Pending::Unknown { why } => {
                ask_unknown_remove(&ui, &name, &why, mounted);
                return;
            }
        }
        if mounted {
            ui.toast(&format!("Disconnecting {name}\u{2026}"));
            let pt = point.clone();
            match on_worker(move || esp_core::unmount(port, &pt).map_err(|e| e.to_string())).await {
                Some(Ok(esp_core::Unmounted::Clean)) => {}
                Some(Ok(esp_core::Unmounted::Detached)) => {
                    refresh(&ui);
                    ui.error(&format!(
                        "Something still has files open in {name}. Close it and try Remove again."
                    ));
                    return;
                }
                Some(Err(e)) => {
                    ui.error(&format!(
                        "Could not disconnect {name}, nothing was removed: {e}"
                    ));
                    return;
                }
                None => return,
            }
        }
        // Ask again now that nothing is mounted (a write may have landed in between).
        let n = name.clone();
        let again = on_worker(move || unmounted_pending(port, &n)).await;
        match again {
            Some(Pending::Clear) => {}
            Some(Pending::Waiting { files, bytes, .. }) => {
                ask_finish_first(&ui, &name, files, bytes, false);
                return;
            }
            Some(Pending::Unknown { why }) => {
                ask_unknown_remove(&ui, &name, &why, false);
                return;
            }
            None => return,
        }
        // Free its cache the rclone way, only in Oortery's own cache root.
        if ui.cache_root.is_some() {
            let n = name.clone();
            let freed = on_worker(move || {
                let fs = esp_core::session::fs_for(&n);
                esp_core::pending::evict_cache(port, &fs)
            })
            .await;
            if let Some(Err(e)) = freed {
                esp_core::diag::info(format!("Freeing the cache of {name}: {e:#}"));
            }
        }
        let _ = esp_core::ledger::update(|l| {
            l.forget(&name);
            true
        });
        finish_remove(&ui, &name);
    });
}

/// Uploads are waiting: offer to finish them first (no mount needed), never to throw them away.
fn ask_finish_first(ui: &Rc<Ui>, name: &str, files: usize, bytes: i64, mounted: bool) {
    let dialog = adw::AlertDialog::new(
        Some(&format!("{name} still has uploads to finish")),
        Some(&format!(
            "{} {} not finished uploading to {name}. Removing {name} now would throw them away.\n\n\
             Oortery can finish them first, without opening the folder. You can keep using the app.",
            waiting_line(files, bytes),
            if files == 1 { "has" } else { "have" }
        )),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("finish", "Finish Uploading First");
    dialog.set_response_appearance("finish", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("finish"));
    dialog.set_close_response("cancel");
    let (ui2, name2) = (ui.clone(), name.to_string());
    dialog.connect_response(None, move |_, resp| {
        if resp == "finish" {
            finish_then_offer_remove(&ui2, &name2, mounted);
        }
    });
    dialog.present(Some(&ui.window));
}

/// Watch rclone finish the uploads (the mount, or the serve-check left running), then ask whether to
/// remove now. Activity shows the uploads meanwhile.
fn finish_then_offer_remove(ui: &Rc<Ui>, name: &str, mounted: bool) {
    let Some(port) = ui.rcd.borrow().as_ref().map(|r| r.port()) else {
        return;
    };
    ui.toast(&format!(
        "Finishing uploads to {name}. Activity shows the progress."
    ));
    crate::quit::watch(ui);
    let (ui, name) = (ui.clone(), name.to_string());
    glib::spawn_future_local(async move {
        let fs = esp_core::session::fs_for(&name);
        let point = point_for(&name);
        loop {
            glib::timeout_future(std::time::Duration::from_secs(5)).await;
            if ui.shutting_down.get() {
                return;
            }
            let (f, p) = (fs.clone(), point.clone());
            let state = on_worker(move || {
                if mounted {
                    mount_pending(port, &p)
                } else {
                    match esp_core::pending::ask_vfs(port, &f) {
                        Ok((q, st)) => esp_core::pending::judge(&q, &st, 0, true),
                        // The server is gone (stopped elsewhere): ask afresh.
                        Err(_) => esp_core::pending::serve_check(port, &f, true).pending,
                    }
                }
            })
            .await;
            match state {
                Some(Pending::Waiting { .. }) => continue,
                Some(Pending::Clear) => break,
                Some(Pending::Unknown { why }) => {
                    ui.error(&format!("Could not follow the uploads to {name}: {why}"));
                    return;
                }
                None => return,
            }
        }
        let dialog = adw::AlertDialog::new(
            Some(&format!("Uploads to {name} finished")),
            Some(&format!("Everything reached {name}. Remove it now?")),
        );
        dialog.add_response("keep", "Keep It");
        dialog.add_response("remove", "Remove");
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("keep"));
        dialog.set_close_response("keep");
        let (ui2, name2) = (ui.clone(), name.clone());
        dialog.connect_response(None, move |_, resp| {
            if resp == "remove" {
                remove_now(&ui2, &name2);
            }
        });
        ui.window.set_visible(true);
        dialog.present(Some(&ui.window));
    });
}

/// rclone could not be asked (the remote cannot be opened: expired sign-in, closed account). Offer to
/// try again, or to remove the connection while leaving anything unsent where rclone keeps it.
fn ask_unknown_remove(ui: &Rc<Ui>, name: &str, why: &str, mounted: bool) {
    let last = esp_core::ledger::load()
        .entries
        .values()
        .filter(|e| e.name == name && e.state == esp_core::ledger::State::Waiting)
        .map(|e| (e.files, e.bytes))
        .fold((0usize, 0i64), |a, b| (a.0 + b.0, a.1 + b.1));
    let mut body = format!("Oortery could not check {name} for unsent uploads: {why}");
    if last.0 > 0 {
        body.push_str(&format!(
            "\n\nLast time it was checked, {} {} waiting.",
            waiting_line(last.0, last.1),
            if last.0 == 1 { "was" } else { "were" }
        ));
    }
    body.push_str(
        "\n\nIf you remove it anyway, anything unsent stays on this computer in rclone's cache; \
         Oortery deletes nothing. Adding a remote with the same name later lets rclone finish it.",
    );
    let dialog = adw::AlertDialog::new(Some(&format!("Could not check {name}")), Some(&body));
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("leave", "Remove, Keep Unsent Files Here");
    dialog.add_response("retry", "Try Again");
    dialog.set_response_appearance("leave", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("retry"));
    dialog.set_close_response("cancel");
    let (ui2, name2) = (ui.clone(), name.to_string());
    dialog.connect_response(None, move |_, resp| match resp {
        "retry" => remove_now(&ui2, &name2),
        "leave" => remove_leaving_unsent(&ui2, &name2, mounted),
        _ => {}
    });
    dialog.present(Some(&ui.window));
}

/// Remove the connection, leaving anything unsent in rclone's cache (recorded as Orphaned, shown in
/// Diagnostics and when a remote of that name is added again). A mounted remote must unmount Clean.
fn remove_leaving_unsent(ui: &Rc<Ui>, name: &str, mounted: bool) {
    let (ui, name) = (ui.clone(), name.to_string());
    glib::spawn_future_local(async move {
        if mounted {
            let Some(port) = ui.rcd.borrow().as_ref().map(|r| r.port()) else {
                return;
            };
            let pt = point_for(&name);
            match on_worker(move || esp_core::unmount(port, &pt).map_err(|e| e.to_string())).await {
                Some(Ok(esp_core::Unmounted::Clean)) => {}
                Some(Ok(esp_core::Unmounted::Detached)) => {
                    ui.error(&format!(
                        "Something still has files open in {name}. Close it and try Remove again."
                    ));
                    return;
                }
                Some(Err(e)) => {
                    ui.error(&format!(
                        "Could not disconnect {name}, nothing was removed: {e}"
                    ));
                    return;
                }
                None => return,
            }
        }
        // Where the unsent files stay: rclone's VFS cache for this remote, under the root rclone
        // reports (config/paths), so Diagnostics can say where they are.
        let port = ui.rcd.borrow().as_ref().map(|r| r.port());
        let n = name.clone();
        let cache = match port {
            Some(port) => on_worker(move || {
                esp_core::engine::cache_dir_at(port).map(|root| format!("{root}/vfs/{n}"))
            })
            .await
            .flatten(),
            None => None,
        };
        let _ = esp_core::ledger::update(|l| {
            l.orphan(&name, cache);
            true
        });
        esp_core::diag::info(format!(
            "Removed {name} while it could not be checked; anything unsent stays in rclone's cache"
        ));
        esp_core::diag::set_engine_lines(esp_core::session::engine_lines());
        finish_remove(&ui, &name);
    });
}

fn finish_remove(ui: &Rc<Ui>, name: &str) {
    // A removed remote's mount is gone, so drop its sidebar bookmark, keep-mounted record, and
    // landing root too.
    esp_core::desktop::remove_place(&point_for(name));
    let _ = esp_core::mountkeep::forget(name);
    let _ = esp_core::roots::forget(name);
    match esp_core::delete_remote(name) {
        Ok(()) => {
            crate::refresh_all(ui);
            ui.toast(&format!("Removed {name}"));
        }
        Err(e) => ui.error(&format!("Could not remove {name}: {e}")),
    }
}

/// Disconnect a mounted remote. Uploads still waiting are named first; the person can wait for them,
/// disconnect anyway (they stay saved and start over next time), or cancel.
fn unmount(ui: &Rc<Ui>, name: &str) {
    let Some(rcd) = ui.rcd.borrow().as_ref().cloned() else {
        refresh(ui);
        return;
    };
    let (ui, name, port) = (ui.clone(), name.to_string(), rcd.port());
    glib::spawn_future_local(async move {
        let p = point_for(&name);
        let state = on_worker(move || mount_pending(port, &p))
            .await
            .unwrap_or(Pending::Unknown {
                why: "the check did not finish".into(),
            });
        if state.is_clear() {
            do_unmount(&ui, &name);
        } else {
            ask_unmount(&ui, &name, &state);
        }
    });
}

/// The words for the Unmount dialog (tested apart from the widgets).
pub(crate) fn unmount_dialog_text(name: &str, state: &Pending) -> (String, String) {
    match state {
        Pending::Waiting {
            files,
            bytes,
            writers,
            ..
        } => {
            let mut body = String::new();
            if *files > 0 {
                body.push_str(&format!(
                    "{} left to upload. ",
                    waiting_line(*files, *bytes)
                ));
            }
            if *writers > 0 {
                body.push_str(&format!(
                    "{writers} file{} still being saved into it. ",
                    if *writers == 1 { " is" } else { "s are" }
                ));
            }
            body.push_str(&format!(
                "If you disconnect now, these uploads stop. They stay saved on this computer and \
                 start over the next time you connect {name}."
            ));
            (format!("{name} is still uploading"), body)
        }
        Pending::Unknown { why } => (
            format!("Could not check uploads to {name}"),
            format!(
                "Oortery could not ask the engine what is still uploading ({why}). If anything is, \
                 disconnecting stops it; it stays saved on this computer and starts over the next \
                 time you connect {name}."
            ),
        ),
        Pending::Clear => (format!("Disconnect {name}?"), String::new()),
    }
}

fn ask_unmount(ui: &Rc<Ui>, name: &str, state: &Pending) {
    let (title, body) = unmount_dialog_text(name, state);
    let dialog = adw::AlertDialog::new(Some(&title), Some(&body));
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("now", "Disconnect Now");
    dialog.add_response("wait", "Wait, Then Disconnect");
    dialog.set_response_appearance("wait", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("wait"));
    dialog.set_close_response("cancel");
    let (ui2, name2) = (ui.clone(), name.to_string());
    dialog.connect_response(None, move |_, resp| match resp {
        "now" => do_unmount(&ui2, &name2),
        "wait" => wait_then_unmount(&ui2, &name2),
        _ => {}
    });
    dialog.present(Some(&ui.window));
}

/// Wait for rclone to finish, then disconnect. A toast offers "Stop Waiting"; 30 s of checks that
/// cannot be answered end the wait and show the dialog again with the reason.
fn wait_then_unmount(ui: &Rc<Ui>, name: &str) {
    let Some(port) = ui.rcd.borrow().as_ref().map(|r| r.port()) else {
        return;
    };
    let stop = Rc::new(std::cell::Cell::new(false));
    let toast = adw::Toast::new(&format!("Waiting for uploads to {name} to finish"));
    toast.set_button_label(Some("Stop Waiting"));
    toast.set_timeout(0);
    {
        let (stop, name) = (stop.clone(), name.to_string());
        let ui = ui.clone();
        toast.connect_button_clicked(move |_| {
            stop.set(true);
            ui.toast(&format!("{name} stays connected"));
        });
    }
    // Closing the toast stops the wait too: nothing then shows that a disconnect is pending.
    let done = Rc::new(std::cell::Cell::new(false));
    {
        let (stop, done, name, ui) = (stop.clone(), done.clone(), name.to_string(), ui.clone());
        toast.connect_dismissed(move |_| {
            if !done.get() && !stop.replace(true) {
                ui.toast(&format!("{name} stays connected"));
            }
        });
    }
    ui.toasts.add_toast(toast.clone());
    crate::quit::watch(ui);
    let (ui, name) = (ui.clone(), name.to_string());
    glib::spawn_future_local(async move {
        let mut unknown_since: Option<std::time::Instant> = None;
        loop {
            glib::timeout_future(std::time::Duration::from_secs(5)).await;
            if stop.get() || ui.shutting_down.get() {
                return;
            }
            let p = point_for(&name);
            let state = on_worker(move || mount_pending(port, &p)).await;
            match state {
                Some(Pending::Clear) => break,
                Some(Pending::Waiting { files, bytes, .. }) => {
                    unknown_since = None;
                    if files > 0 {
                        toast.set_title(&format!(
                            "Waiting for {} to finish uploading to {name}",
                            waiting_line(files, bytes)
                        ));
                    }
                }
                Some(other @ Pending::Unknown { .. }) => {
                    let since = *unknown_since.get_or_insert_with(std::time::Instant::now);
                    if since.elapsed() >= std::time::Duration::from_secs(30) {
                        done.set(true);
                        toast.dismiss();
                        ask_unmount(&ui, &name, &other);
                        return;
                    }
                }
                None => return,
            }
        }
        done.set(true);
        toast.dismiss();
        do_unmount(&ui, &name);
    });
}

fn do_unmount(ui: &Rc<Ui>, name: &str) {
    let Some(rcd) = ui.rcd.borrow().as_ref().cloned() else {
        refresh(ui);
        return;
    };
    // Unmount off the UI thread (a busy mount can be slow to release).
    ui.toast(&format!("Disconnecting {name}\u{2026}"));
    let (port, point_t) = (rcd.port(), point_for(name));
    let (ui_c, name_c) = (ui.clone(), name.to_string());
    glib::spawn_future_local(async move {
        let res =
            on_worker(move || esp_core::unmount(port, &point_t).map_err(|e| e.to_string())).await;
        match res {
            Some(Ok(how)) => {
                esp_core::desktop::remove_place(&point_for(&name_c));
                // The user chose to unmount, so do not auto-remount it next time.
                let _ = esp_core::mountkeep::forget(&name_c);
                refresh(&ui_c);
                ui_c.toast(&match how {
                    esp_core::Unmounted::Clean => format!("Disconnected {name_c}"),
                    esp_core::Unmounted::Detached => format!(
                        "Disconnected {name_c}. Something still had files open, so it finishes \
                         disconnecting when that closes."
                    ),
                });
            }
            Some(Err(e)) => {
                refresh(&ui_c);
                ui_c.toast(&format!("Could not disconnect {name_c}: {e}"));
            }
            None => {}
        }
    });
}

/// After start: check, one remote at a time, the remotes the ledger has not heard about (first run,
/// after an unclean exit, new remotes), the rclone way. Skips remotes that are mounted or served (their
/// own VFS answers), respects backoff, and on the legacy cache root waits while another rclone that
/// holds a VFS is running (rclone's docs: two rclones on one cache can corrupt data). A check that finds
/// uploads leaves rclone finishing them and says so.
pub fn start_background_checks(ui: &Rc<Ui>) {
    let ui = ui.clone();
    glib::spawn_future_local(async move {
        // Let the remembered mounts come up first.
        glib::timeout_future(std::time::Duration::from_secs(20)).await;
        let due = esp_core::ledger::load().due_checks(esp_core::now_unix());
        if due.is_empty() || ui.shutting_down.get() {
            esp_core::diag::set_engine_lines(esp_core::session::engine_lines());
            return;
        }
        let rcd = match ui.ensure_rcd() {
            Ok(r) => r,
            Err(e) => {
                esp_core::diag::error(format!("Upload checks could not start the engine: {e:#}"));
                return;
            }
        };
        let (port, pid, legacy) = (rcd.port(), rcd.pid(), ui.cache_root.is_none());
        let (tx, rx) = async_channel::unbounded::<(String, Pending)>();
        std::thread::spawn(move || {
            if legacy {
                let others = esp_core::cachedir::other_vfs_holders(pid);
                if !others.is_empty() {
                    esp_core::diag::info(format!(
                        "Upload checks wait: another rclone is running ({})",
                        others.join("; ")
                    ));
                    return;
                }
            }
            // A mount is named by its folder (Oortery mounts each remote at a folder named after it;
            // rclone reports an alias remote's mount by its target path, not its name).
            let mut busy: std::collections::HashSet<String> = esp_core::list_mounts(port)
                .unwrap_or_default()
                .into_iter()
                .flat_map(|m| {
                    [
                        esp_core::ledger::name_of(&m.fs).to_string(),
                        esp_core::pending::mount_name(&m.mount_point),
                    ]
                })
                .chain(
                    esp_core::pending::list_serves(port)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(_, fs)| esp_core::ledger::name_of(&fs).to_string()),
                )
                .collect();
            for fs in due {
                let name = esp_core::ledger::name_of(&fs).to_string();
                if busy.contains(&name) {
                    continue;
                }
                let c = esp_core::pending::serve_check(port, &fs, true);
                esp_core::session::record_serve_check(&fs, &c);
                // Never open an overlapping VFS of the same remote while one is still uploading; other
                // remotes are checked as usual. An Unknown answer holds nothing back.
                if c.serve_id.is_some() {
                    busy.insert(name);
                }
                let _ = tx.send_blocking((fs, c.pending));
            }
        });
        while let Ok((fs, pending)) = rx.recv().await {
            let name = esp_core::ledger::name_of(&fs).to_string();
            match pending {
                Pending::Waiting { files, .. } if files > 0 => {
                    crate::quit::notice_resumed(&ui, &name, files);
                }
                Pending::Unknown { why } => {
                    esp_core::diag::info(format!(
                        "Could not check {name} for unsent uploads: {why}"
                    ));
                }
                _ => {}
            }
        }
        esp_core::diag::set_engine_lines(esp_core::session::engine_lines());
    });
}

/// Audit aid (debug builds only): ESP_AUDIT_ACTIONS="mount:Name:5,unmount:Name:30,remove:Name:60"
/// runs the same functions the Mount, Unmount and Remove buttons run, after the given seconds.
pub fn audit_actions(ui: &Rc<Ui>) {
    let Some(spec) = crate::aid("ESP_AUDIT_ACTIONS") else {
        return;
    };
    for item in spec.split(',') {
        let mut p = item.splitn(3, ':');
        let (Some(act), Some(name), Some(secs)) = (
            p.next(),
            p.next(),
            p.next().and_then(|s| s.parse::<u32>().ok()),
        ) else {
            continue;
        };
        let (ui, act, name) = (ui.clone(), act.to_string(), name.to_string());
        glib::timeout_add_seconds_local_once(secs, move || {
            esp_core::diag::info(format!("audit aid: {act} {name}"));
            match act.as_str() {
                "mount" => mount(&ui, &name),
                "unmount" => unmount(&ui, &name),
                "remove" => remove_now(&ui, &name),
                "confirm-remove" => confirm_remove_remote(&ui, &name),
                _ => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmount_dialog_words_are_honest() {
        let (t, b) = unmount_dialog_text(
            "Internxt",
            &Pending::Waiting {
                files: 11,
                bytes: 12_000_000_000,
                writers: 1,
                uploading: 4,
                errored: 0,
            },
        );
        assert_eq!(t, "Internxt is still uploading");
        assert!(b.starts_with("11 files ("), "{b}");
        assert!(b.contains("1 file is still being saved into it."), "{b}");
        assert!(
            b.contains("start over the next time you connect Internxt"),
            "{b}"
        );
        let (t, b) = unmount_dialog_text(
            "R2",
            &Pending::Unknown {
                why: "timed out".into(),
            },
        );
        assert_eq!(t, "Could not check uploads to R2");
        assert!(b.contains("timed out") && b.contains("starts over"), "{b}");
    }
}
