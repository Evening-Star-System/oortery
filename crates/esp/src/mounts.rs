//! The Mounts page: make a connected cloud appear as a folder on this computer. Each remote
//! gets a Mount / Unmount toggle driven by the shared rcd daemon (the same one that runs
//! syncs). Mounts live for the app session; the default mountpoint is `$HOME/Oortery/<remote>`.

use crate::Ui;
use adw::prelude::*;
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

    col.append(&heading);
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
    let root = esp_core::roots::get(name).unwrap_or_default();
    let fs = if root.is_empty() {
        format!("{name}:")
    } else {
        format!("{name}:{root}")
    };
    // Keep the fs string for a post-mount cache pre-warm (the mount thread consumes its own copy).
    let fs_warm = fs.clone();
    let (port, fs, point_t) = (rcd.port(), fs, point.clone());
    std::thread::spawn(move || {
        // Check the upload queue the moment the mount is up, before anyone can save into it: rclone
        // re-queues the previous session's unfinished uploads while mounting, so whatever is queued
        // now is exactly what is being resumed.
        let res =
            esp_core::mount(port, &fs, &point_t).map(|()| {
                match esp_core::pending::check_mount(port, &point_t) {
                    Some(esp_core::pending::MountCheck::Known(s)) => s.queued.len(),
                    _ => 0,
                }
            });
        let _ = tx.send_blocking(res.map_err(|e| e.to_string()));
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

/// Unmount the remote if it is mounted, then delete its config and refresh everything.
fn remove_now(ui: &Rc<Ui>, name: &str) {
    let point = point_for(name);
    let mounted = ui
        .rcd
        .borrow()
        .as_ref()
        .map(|rcd| esp_core::is_mounted(rcd.port(), Path::new(&point)))
        .unwrap_or(false);

    if mounted {
        if let Some(rcd) = ui.rcd.borrow().as_ref().cloned() {
            ui.toast(&format!("Unmounting {name}\u{2026}"));
            let (tx, rx) = async_channel::bounded(1);
            let (port, point_t) = (rcd.port(), point);
            std::thread::spawn(move || {
                let _ =
                    tx.send_blocking(esp_core::unmount(port, &point_t).map_err(|e| e.to_string()));
            });
            let (ui_c, name_c) = (ui.clone(), name.to_string());
            glib::spawn_future_local(async move {
                let _ = rx.recv().await; // proceed whether or not the unmount reported success
                finish_remove(&ui_c, &name_c);
            });
            return;
        }
    }
    finish_remove(ui, name);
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

fn unmount(ui: &Rc<Ui>, name: &str) {
    let Some(rcd) = ui.rcd.borrow().as_ref().cloned() else {
        refresh(ui);
        return;
    };
    // Unmount off the UI thread too, for the same reason (a busy mount can be slow to release).
    ui.toast(&format!("Unmounting {name}\u{2026}"));
    let (tx, rx) = async_channel::bounded(1);
    let (port, point_t) = (rcd.port(), point_for(name));
    std::thread::spawn(move || {
        let _ = tx.send_blocking(esp_core::unmount(port, &point_t).map_err(|e| e.to_string()));
    });
    let (ui_c, name_c) = (ui.clone(), name.to_string());
    glib::spawn_future_local(async move {
        match rx.recv().await {
            Ok(Ok(())) => {
                esp_core::desktop::remove_place(&point_for(&name_c));
                // The user chose to unmount, so do not auto-remount it next time.
                let _ = esp_core::mountkeep::forget(&name_c);
                refresh(&ui_c);
                ui_c.toast(&format!("Unmounted {name_c}"));
            }
            Ok(Err(e)) => {
                refresh(&ui_c);
                ui_c.toast(&format!("Could not unmount {name_c}: {e}"));
            }
            Err(_) => {}
        }
    });
}
