//! Shared folders (multi-device-sync S9): one folder kept the same on every chosen device through
//! Oortery's Syncthing engine, and in step with every chosen cloud through rclone bisync, run by ONE
//! computer (the updater). This page lists them with a plain status per copy, creates new ones,
//! walks the first run (preview, choice, start), and runs each folder on its own after changes,
//! hourly and on demand. All long work runs on worker threads (RcPort / StCtl).

use crate::Ui;
use adw::prelude::*;
use esp_core::sharedcfg::{self, CloudCfg, SharedFolder};
use gtk::glib;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Minimum gap between two runs of one folder triggered by changes (each run lists every side).
const MIN_GAP: Duration = Duration::from_secs(120);
/// A folder with no change still runs at least this often (edits made directly in a cloud).
const HOURLY: Duration = Duration::from_secs(3600);

/// Page handles plus the service state that lives for the app's lifetime.
pub struct SharedPage {
    pub widget: gtk::Widget,
    pub list: gtk::ListBox,
    pub new_btn: gtk::Button,
}

#[derive(Default)]
pub struct SharedState {
    /// Folder id -> one-line status for its row.
    pub status: RefCell<HashMap<String, String>>,
    /// Folder id -> per-cloud last outcome lines.
    pub clouds: RefCell<HashMap<String, Vec<String>>>,
    pub running: RefCell<HashSet<String>>,
    pub dirty: RefCell<HashSet<String>>,
    pub last_run: RefCell<HashMap<String, Instant>>,
    pub watcher: RefCell<Option<esp_core::watch::LiveWatcher>>,
    pub rx: RefCell<Option<std::sync::mpsc::Receiver<String>>>,
    pub started: std::cell::Cell<bool>,
    /// Bounds the problem-log lines for good runs (openspec shared-folder-run-log).
    pub log_gate: RefCell<sharedcfg::RunLogGate>,
    /// Rows the person has expanded, kept open across refreshes.
    pub expanded: RefCell<HashSet<String>>,
}

pub fn page() -> SharedPage {
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(820);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 14);
    col.set_margin_top(24);
    col.set_margin_bottom(24);
    col.set_margin_start(24);
    col.set_margin_end(24);
    let heading = gtk::Label::new(Some("Shared folders"));
    heading.add_css_class("title-4");
    heading.set_xalign(0.0);
    let sub = gtk::Label::new(Some(
        "One folder, the same on all your devices and kept in step with your clouds. Nothing is \
         ever silently overwritten: replaced and deleted files are kept for 30 days.",
    ));
    sub.add_css_class("dim");
    sub.set_xalign(0.0);
    sub.set_wrap(true);
    col.append(&crate::help::heading(&heading, &crate::help::SHARED));
    col.append(&sub);
    let new_btn = gtk::Button::with_label("New shared folder");
    new_btn.add_css_class("suggested-action");
    new_btn.set_valign(gtk::Align::Center);
    let group = adw::PreferencesGroup::builder()
        .title("Your shared folders")
        .build();
    group.set_header_suffix(Some(&new_btn));
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);
    group.add(&list);
    col.append(&group);
    scroll.set_child(Some(&col));
    clamp.set_child(Some(&scroll));
    SharedPage {
        widget: clamp.upcast(),
        list,
        new_btn,
    }
}

/// Rebuild the list from the saved folders and the live status.
pub fn refresh(ui: &Rc<Ui>) {
    while let Some(c) = ui.shared_list.first_child() {
        ui.shared_list.remove(&c);
    }
    let folders = sharedcfg::load().unwrap_or_default();
    if folders.is_empty() {
        let row = adw::ActionRow::builder()
            .title("No shared folders yet")
            .css_classes(["empty-row"])
            .subtitle(
                "Pick a folder (for example a Cryptomator vault), your devices and your clouds.",
            )
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("folder-remote-symbolic"));
        ui.shared_list.append(&row);
        return;
    }
    for f in folders {
        let status = ui
            .shared
            .status
            .borrow()
            .get(&f.id)
            .cloned()
            .unwrap_or_else(|| default_status(&f));
        let exp = adw::ExpanderRow::builder()
            .title(&f.label)
            .subtitle(&status)
            .build();
        exp.add_prefix(&gtk::Image::from_icon_name("folder-remote-symbolic"));
        let lines = ui
            .shared
            .clouds
            .borrow()
            .get(&f.id)
            .cloned()
            .unwrap_or_default();
        for c in f.clouds_in_order() {
            let mode = if c.copy_only { "Copy only" } else { "Two-way" };
            let role = if c.record {
                " \u{b7} copy of record"
            } else {
                ""
            };
            let last = lines
                .iter()
                .find(|l| l.starts_with(&c.fs()))
                .map(|l| l[c.fs().len()..].trim_start_matches(':').trim().to_string())
                .unwrap_or_else(|| "Not run yet".into());
            let row = adw::ActionRow::builder()
                .title(format!("{}{role}", c.fs()))
                .subtitle(format!("{mode} \u{b7} {last}"))
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("network-server-symbolic"));
            exp.add_row(&row);
        }
        let conflicts = conflict_files(&f.local_path);
        if !conflicts.is_empty() {
            let row = adw::ActionRow::builder()
                .title(format!("{} conflict copies to look at", conflicts.len()))
                .subtitle(
                    conflicts
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", "),
                )
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
            exp.add_row(&row);
        }
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.set_margin_top(8);
        actions.set_margin_bottom(8);
        actions.set_margin_start(12);
        if f.first_run_done {
            let run = gtk::Button::with_label("Update clouds now");
            let (u, id) = (ui.clone(), f.id.clone());
            run.connect_clicked(move |_| run_now(&u, &id));
            let take = gtk::Button::with_label("Let this computer update the clouds");
            let (u, id) = (ui.clone(), f.id.clone());
            take.connect_clicked(move |_| confirm_takeover(&u, &id));
            let verify = gtk::Button::with_label("Check the cloud copies");
            let (u, id) = (ui.clone(), f.id.clone());
            verify.connect_clicked(move |_| verify_now(&u, &id));
            actions.append(&run);
            actions.append(&verify);
            actions.append(&take);
        } else {
            let first = gtk::Button::with_label("Review and start the first run");
            first.add_css_class("suggested-action");
            let (u, id) = (ui.clone(), f.id.clone());
            first.connect_clicked(move |_| first_run_dialog(&u, &id));
            actions.append(&first);
        }
        exp.add_row(&actions);
        ui.shared_list.append(&exp);
    }
}

fn default_status(f: &SharedFolder) -> String {
    if !f.first_run_done {
        "First run needed".into()
    } else {
        "Waiting for the next update".into()
    }
}

/// Conflict copies in the folder: Syncthing's `.sync-conflict-` and the cloud link's
/// `.sync-conflict-<date>N` names (both contain "sync-conflict").
fn conflict_files(root: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![std::path::PathBuf::from(root)];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name == ".stversions" || name == ".stfolder" {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if name.contains("sync-conflict") {
                out.push(
                    p.strip_prefix(root)
                        .map(|r| r.to_string_lossy().into_owned())
                        .unwrap_or(name),
                );
            }
            if out.len() >= 200 {
                return out;
            }
        }
    }
    out
}

fn set_status(ui: &Rc<Ui>, id: &str, s: &str) {
    ui.shared
        .status
        .borrow_mut()
        .insert(id.to_string(), s.to_string());
    refresh(ui);
}

/// Start the engine (once), resume anything a crash left paused, watch every folder, and run due
/// folders from a timer. Called at start when shared folders exist, and after creating one.
pub fn start_service(ui: &Rc<Ui>) {
    if ui.shared.started.get() {
        rewatch(ui);
        return;
    }
    if sharedcfg::load().unwrap_or_default().is_empty() {
        return;
    }
    ui.shared.started.set(true);
    {
        let all = sharedcfg::load().unwrap_or_default();
        let watched: Vec<&str> = all
            .iter()
            .filter(|f| f.first_run_done)
            .map(|f| f.id.as_str())
            .collect();
        esp_core::diag::info(format!(
            "shared folders: {} set up, {} watched (first run done): {}",
            all.len(),
            watched.len(),
            watched.join(", ")
        ));
    }
    with_engine(ui, |ui, d| {
        let ctl = d.ctl();
        for f in sharedcfg::load().unwrap_or_default() {
            // A folder saved here but missing from the engine (a reset engine config) is set up
            // again with the same safe join rule; nothing local is published without a choice.
            if ctl.folder_type(&f.id).is_err() {
                let again = ctl
                    .create_shared_folder(&f.id, &f.label, std::path::Path::new(&f.local_path))
                    .and_then(|_| {
                        f.devices
                            .iter()
                            .try_for_each(|dev| ctl.share_folder_with(&f.id, dev))
                    });
                if let Err(e) = again {
                    esp_core::diag::error(format!(
                        "shared {}: could not set the folder up again: {e:#}",
                        f.id
                    ));
                }
            }
            if let Ok(dir) = sharedcfg::state_dir(&f.id) {
                let resumed = esp_core::updater::recover_paused(&ctl, &dir.join("scratch"));
                if !resumed.is_empty() {
                    ui.toast(&format!(
                        "Resumed \"{}\" after an interrupted update",
                        f.label
                    ));
                }
            }
        }
        rewatch(ui);
        let u = ui.clone();
        glib::timeout_add_local(Duration::from_secs(5), move || {
            tick(&u);
            glib::ControlFlow::Continue
        });
    });
}

fn rewatch(ui: &Rc<Ui>) {
    let folders = sharedcfg::load().unwrap_or_default();
    let watched: Vec<(String, std::path::PathBuf)> = folders
        .iter()
        .filter(|f| f.first_run_done)
        .map(|f| (f.id.clone(), std::path::PathBuf::from(&f.local_path)))
        .collect();
    *ui.shared.watcher.borrow_mut() = None;
    if watched.is_empty() {
        return;
    }
    match esp_core::watch::start(watched) {
        Ok((w, rx)) => {
            *ui.shared.watcher.borrow_mut() = Some(w);
            *ui.shared.rx.borrow_mut() = Some(rx);
        }
        Err(e) => esp_core::diag::info(format!("shared folders: watcher could not start: {e}")),
    }
}

fn tick(ui: &Rc<Ui>) {
    if ui.shutting_down.get() {
        return;
    }
    if let Some(rx) = ui.shared.rx.borrow().as_ref() {
        while let Ok(id) = rx.try_recv() {
            ui.shared.dirty.borrow_mut().insert(id);
        }
    }
    let now = Instant::now();
    for f in sharedcfg::load()
        .unwrap_or_default()
        .into_iter()
        .filter(|f| f.first_run_done)
    {
        if ui.shared.running.borrow().contains(&f.id) {
            continue;
        }
        let last = ui.shared.last_run.borrow().get(&f.id).copied();
        let since = last.map(|t| now.duration_since(t));
        let dirty = ui.shared.dirty.borrow().contains(&f.id);
        let due = match since {
            None => true,
            Some(s) => (dirty && s >= MIN_GAP) || s >= HOURLY,
        };
        if due {
            ui.shared.dirty.borrow_mut().remove(&f.id);
            run_folder(ui, f);
        }
    }
}

/// Make sure the Syncthing engine runs, then call `then` on the UI thread with it.
fn with_engine(ui: &Rc<Ui>, then: impl Fn(&Rc<Ui>, Rc<esp_core::Syncthingd>) + 'static) {
    if let Some(d) = ui.syncthingd.borrow().as_ref().cloned() {
        then(ui, d);
        return;
    }
    crate::peers::refresh(ui);
    let u = ui.clone();
    let deadline = Instant::now() + Duration::from_secs(40);
    glib::timeout_add_local(Duration::from_millis(300), move || {
        if let Some(d) = u.syncthingd.borrow().as_ref().cloned() {
            then(&u, d);
            return glib::ControlFlow::Break;
        }
        if Instant::now() > deadline {
            u.error("The sync engine did not start, so shared folders cannot update right now.");
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });
}

fn me(d: &esp_core::Syncthingd) -> (String, String) {
    let id = d.device_id().unwrap_or_default();
    let name = std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "This computer".into());
    (id, name)
}

fn outcome_text(o: &esp_core::updater::CloudOutcome) -> String {
    use esp_core::updater::CloudOutcome as O;
    match o {
        O::Done => "Current".into(),
        O::StoodDown { holder } => format!("Updated by {holder}"),
        O::ListingLagged(n) => format!(
            "Waiting: the cloud is still catching up ({} files)",
            n.len()
        ),
        O::NamesLost(n) => format!(
            "Stopped: {} names did not survive in this cloud; consider Copy only",
            n.len()
        ),
        O::Stalled => "Stopped: no progress for 15 minutes; will retry".into(),
        O::Failed(e) => format!("Problem: {}", first_line(e)),
    }
}

/// A run error in words for the row; the full text goes to Diagnostics.
fn plain_problem(e: &str) -> String {
    if e.contains("files cannot sync on this device") || e.contains("still syncing between devices")
    {
        first_line(e)
    } else if e.contains("/rest/db/") || e.contains("syncthing") {
        "The sync engine could not reach this folder; Oortery will retry. Details are in Diagnostics.".into()
    } else if e.contains("first run") {
        first_line(e)
    } else {
        "Could not update the clouds this time; Oortery will retry. Details are in Diagnostics."
            .into()
    }
}

fn now_secs() -> i64 {
    glib::real_time() / 1_000_000
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(160).collect()
}

/// One background run of a folder.
fn run_folder(ui: &Rc<Ui>, f: SharedFolder) {
    let rcd = match ui.ensure_rcd() {
        Ok(r) => r,
        Err(e) => {
            if ui
                .shared
                .log_gate
                .borrow_mut()
                .problem_due(&f.id, now_secs())
            {
                esp_core::diag::info(format!(
                    "shared {}: not updated, the engine is not running: {e}",
                    f.id
                ));
            }
            return set_status(ui, &f.id, &format!("Engine not running: {e}"));
        }
    };
    let Some(d) = ui.syncthingd.borrow().as_ref().cloned() else {
        return;
    };
    let (ctl, port, (id, name)) = (d.ctl(), esp_core::engine::RcPort(rcd.port()), me(&d));
    ui.shared.running.borrow_mut().insert(f.id.clone());
    ui.shared
        .last_run
        .borrow_mut()
        .insert(f.id.clone(), Instant::now());
    set_status(ui, &f.id, "Updating clouds\u{2026}");
    let (tx, rx) = async_channel::bounded(1);
    let fc = f.clone();
    std::thread::spawn(move || {
        let r = sharedcfg::run_folder(&ctl, &port, &fc, (&id, &name)).map_err(|e| format!("{e:#}"));
        let _ = tx.send_blocking(r);
    });
    let u = ui.clone();
    glib::spawn_future_local(async move {
        let r = rx
            .recv()
            .await
            .unwrap_or_else(|_| Err("the update stopped unexpectedly".into()));
        u.shared.running.borrow_mut().remove(&f.id);
        match r {
            Ok(outs) => {
                let lines: Vec<String> = outs
                    .iter()
                    .map(|(c, o)| format!("{c}: {}", outcome_text(o)))
                    .collect();
                let all_ok = outs.iter().all(|(_, o)| {
                    matches!(
                        o,
                        esp_core::updater::CloudOutcome::Done
                            | esp_core::updater::CloudOutcome::StoodDown { .. }
                    )
                });
                for (c, o) in &outs {
                    if !matches!(
                        o,
                        esp_core::updater::CloudOutcome::Done
                            | esp_core::updater::CloudOutcome::StoodDown { .. }
                    ) {
                        esp_core::diag::error(format!("shared {}: {c}: {o:?}", f.id));
                    }
                }
                if all_ok && u.shared.log_gate.borrow_mut().ok_due(&f.id, now_secs()) {
                    esp_core::diag::info(format!(
                        "shared {}: up to date; {}",
                        f.id,
                        lines.join("; ")
                    ));
                }
                u.shared.clouds.borrow_mut().insert(f.id.clone(), lines);
                let when = glib::DateTime::now_local()
                    .ok()
                    .and_then(|t| t.format("%H:%M").ok())
                    .map(|g| g.to_string())
                    .unwrap_or_default();
                set_status(
                    &u,
                    &f.id,
                    &if all_ok {
                        format!("Up to date \u{b7} checked at {when}")
                    } else {
                        "Needs attention".into()
                    },
                );
            }
            Err(e) => {
                esp_core::diag::error(format!("shared {}: {e}", f.id));
                set_status(&u, &f.id, &plain_problem(&e));
            }
        }
    });
}

fn find(id: &str) -> Option<SharedFolder> {
    sharedcfg::load().ok()?.into_iter().find(|f| f.id == id)
}

fn run_now(ui: &Rc<Ui>, id: &str) {
    if let Some(f) = find(id) {
        if !ui.shared.running.borrow().contains(id) {
            run_folder(ui, f);
        }
    }
}

fn verify_now(ui: &Rc<Ui>, id: &str) {
    let Some(f) = find(id) else { return };
    let rcd = match ui.ensure_rcd() {
        Ok(r) => r,
        Err(e) => return ui.error(&format!("{e}")),
    };
    let port = esp_core::engine::RcPort(rcd.port());
    set_status(ui, id, "Checking the cloud copies\u{2026}");
    let (tx, rx) = async_channel::bounded(1);
    let fc = f.clone();
    std::thread::spawn(move || {
        let caps = |fs: &str| esp_core::cloudlink::caps_at(&port, fs);
        let r =
            sharedcfg::links_for(&fc, &caps, &esp_core::updater::stamp_now()).and_then(|links| {
                links
                    .iter()
                    .map(|(l, _, _)| {
                        esp_core::updater::verify(&port, l).map(|v| (l.cloud.clone(), v))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()
            });
        let _ = tx.send_blocking(r.map_err(|e| format!("{e:#}")));
    });
    let (u, id) = (ui.clone(), id.to_string());
    glib::spawn_future_local(async move {
        match rx.recv().await {
            Ok(Ok(reps)) => {
                let bad: Vec<String> = reps
                    .iter()
                    .filter(|(_, r)| !r.clean())
                    .map(|(c, r)| {
                        format!(
                            "{c}: {} differ, {} missing",
                            r.differ.len(),
                            r.missing_in_cloud.len()
                        )
                    })
                    .collect();
                if bad.is_empty() {
                    set_status(&u, &id, "Checked: every cloud copy matches");
                } else {
                    set_status(
                        &u,
                        &id,
                        "Check found differences; the next update will fix them",
                    );
                    esp_core::diag::info(format!("shared {id} verify: {}", bad.join("; ")));
                }
            }
            Ok(Err(e)) => set_status(&u, &id, &format!("Check failed: {}", first_line(&e))),
            Err(_) => {}
        }
    });
}

fn confirm_takeover(ui: &Rc<Ui>, id: &str) {
    let Some(f) = find(id) else { return };
    let dialog = adw::AlertDialog::new(
        Some("Let this computer update the clouds?"),
        Some(
            "The computer that updates them now will stand down. Files that were deleted while it \
             was away may come back once (they are kept, never lost); you can delete them again.",
        ),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("take", "Take over");
    dialog.set_response_appearance("take", adw::ResponseAppearance::Suggested);
    let u = ui.clone();
    dialog.connect_response(None, move |_, r| {
        if r != "take" {
            return;
        }
        let rcd = match u.ensure_rcd() {
            Ok(r) => r,
            Err(e) => return u.error(&format!("{e}")),
        };
        let Some(d) = u.syncthingd.borrow().as_ref().cloned() else {
            return;
        };
        let (port, (me_id, me_name)) = (esp_core::engine::RcPort(rcd.port()), me(&d));
        let fc = f.clone();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let caps = |fs: &str| esp_core::cloudlink::caps_at(&port, fs);
            let r =
                sharedcfg::links_for(&fc, &caps, &esp_core::updater::stamp_now()).map(|links| {
                    let ls: Vec<_> = links.into_iter().map(|(l, _, _)| l).collect();
                    let scratch = sharedcfg::state_dir(&fc.id)
                        .map(|d| d.join("scratch"))
                        .unwrap_or_default();
                    esp_core::updater::hand_over(
                        &port,
                        &ls,
                        (&me_id, &me_name),
                        &scratch,
                        Duration::from_secs(10),
                    )
                    .into_iter()
                    .all(|r| matches!(r, Ok(true)))
                });
            let _ = tx.send_blocking(r.map_err(|e| format!("{e:#}")));
        });
        let (u2, id2) = (u.clone(), f.id.clone());
        glib::spawn_future_local(async move {
            match rx.recv().await {
                Ok(Ok(true)) => {
                    u2.toast("This computer now updates the clouds");
                    run_now(&u2, &id2);
                }
                Ok(Ok(false)) => {
                    u2.error("Another computer took over at the same moment; try again.")
                }
                Ok(Err(e)) => u2.error(&format!("Could not take over: {e}")),
                Err(_) => {}
            }
        });
    });
    dialog.present(Some(&ui.window));
}

/// Create a shared folder: name, local folder, devices to share with, clouds (one copy of record).
pub fn new_dialog(ui: &Rc<Ui>) {
    let name = adw::EntryRow::builder().title("Name (e.g. Vault)").build();
    let path = adw::EntryRow::builder()
        .title("Folder on this computer")
        .build();
    let browse = gtk::Button::from_icon_name("folder-open-symbolic");
    browse.set_valign(gtk::Align::Center);
    browse.add_css_class("flat");
    path.add_suffix(&browse);
    {
        let (u, p) = (ui.clone(), path.clone());
        browse.connect_clicked(move |_| {
            let p2 = p.clone();
            crate::folder_browser::present(
                &u,
                "/".into(),
                crate::folder_browser::local_default_start(),
                Rc::new(move |sub: String| {
                    p2.set_text(&format!("/{}", sub.trim_start_matches('/')))
                }),
            );
        });
    }
    let top = gtk::ListBox::new();
    top.add_css_class("boxed-list");
    top.set_selection_mode(gtk::SelectionMode::None);
    top.append(&name);
    top.append(&path);

    // Devices: the paired Syncthing peers.
    let devs = gtk::ListBox::new();
    devs.add_css_class("boxed-list");
    devs.set_selection_mode(gtk::SelectionMode::None);
    let dev_checks: Rc<RefCell<Vec<(String, gtk::CheckButton)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let peers = ui
        .syncthingd
        .borrow()
        .as_ref()
        .and_then(|d| d.peer_ids().ok())
        .unwrap_or_default();
    if peers.is_empty() {
        devs.append(
            &adw::ActionRow::builder()
                .title("No paired devices yet")
                .subtitle("Pair them on the Peers page; you can share later.")
                .build(),
        );
    }
    for p in peers {
        let row = adw::ActionRow::builder()
            .title(p.chars().take(7).collect::<String>())
            .build();
        let c = gtk::CheckButton::new();
        c.set_active(true);
        row.add_prefix(&c);
        row.set_activatable_widget(Some(&c));
        devs.append(&row);
        dev_checks.borrow_mut().push((p, c));
    }

    // Clouds: every configured remote, with a path, Two-way or Copy only, and the record choice.
    let clouds = gtk::ListBox::new();
    clouds.add_css_class("boxed-list");
    clouds.set_selection_mode(gtk::SelectionMode::None);
    type CloudRow = (
        String,
        gtk::CheckButton,
        adw::EntryRow,
        gtk::CheckButton,
        gtk::Switch,
    );
    let cloud_rows: Rc<RefCell<Vec<CloudRow>>> = Rc::new(RefCell::new(Vec::new()));
    let mut first_radio: Option<gtk::CheckButton> = None;
    for r in esp_core::list_remotes().unwrap_or_default() {
        let use_it = gtk::CheckButton::with_label(&r.name);
        let p = adw::EntryRow::builder()
            .title(format!("Folder in {}", r.name))
            .build();
        let rec = gtk::CheckButton::with_label("Copy of record");
        if let Some(fr) = &first_radio {
            rec.set_group(Some(fr));
        } else {
            first_radio = Some(rec.clone());
        }
        let copy_only = gtk::Switch::new();
        copy_only.set_valign(gtk::Align::Center);
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        line.set_margin_top(6);
        line.set_margin_bottom(6);
        line.set_margin_start(12);
        line.append(&use_it);
        line.append(&rec);
        let co = gtk::Label::new(Some("Copy only"));
        co.add_css_class("dim");
        line.append(&co);
        line.append(&copy_only);
        clouds.append(&line);
        clouds.append(&p);
        cloud_rows
            .borrow_mut()
            .push((r.name.clone(), use_it, p, rec, copy_only));
    }

    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let lab = |t: &str| {
        let l = gtk::Label::new(Some(t));
        l.add_css_class("heading");
        l.set_xalign(0.0);
        l
    };
    body.append(&top);
    body.append(&lab("Share with these devices"));
    body.append(&devs);
    body.append(&lab("Keep in step with these clouds"));
    body.append(&clouds);
    let note = gtk::Label::new(Some(
        "The copy of record wins on the first run where versions differ (the other version is kept). \
         Copy only sends changes up but never brings edits made in that cloud down.",
    ));
    note.add_css_class("caption");
    note.add_css_class("dim");
    note.set_wrap(true);
    note.set_xalign(0.0);
    body.append(&note);
    let snaps_row = adw::SwitchRow::builder()
        .title("Daily snapshots in the copy of record")
        .subtitle("Kept 30 days, then weekly for a year. A recovery sheet is saved to Downloads.")
        .active(true)
        .build();
    let snaps = snaps_row.clone();
    let snaps_list = gtk::ListBox::new();
    snaps_list.add_css_class("boxed-list");
    snaps_list.set_selection_mode(gtk::SelectionMode::None);
    snaps_list.append(&snaps_row);
    body.append(&snaps_list);
    body.set_margin_top(12);
    body.set_margin_bottom(18);
    body.set_margin_start(18);
    body.set_margin_end(18);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_hscrollbar_policy(gtk::PolicyType::Never);
    scroll.set_vexpand(true);
    scroll.set_child(Some(&body));

    let dialog = adw::Dialog::builder()
        .title("New shared folder")
        .content_width(600)
        .content_height(680)
        .build();
    let header = adw::HeaderBar::new();
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);
    let cancel = gtk::Button::with_label("Cancel");
    let create = gtk::Button::with_label("Create");
    create.add_css_class("suggested-action");
    header.pack_start(&cancel);
    header.pack_end(&create);
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.set_content(Some(&scroll));
    dialog.set_child(Some(&tv));
    {
        let d = dialog.clone();
        cancel.connect_clicked(move |_| {
            d.close();
        });
    }
    let u = ui.clone();
    let dlg = dialog.clone();
    create.connect_clicked(move |_| {
        let label = name.text().trim().to_string();
        let local = path.text().trim().to_string();
        if label.is_empty() || !local.starts_with('/') {
            return u.error("Give the folder a name and choose a folder on this computer.");
        }
        let chosen: Vec<CloudCfg> = cloud_rows
            .borrow()
            .iter()
            .filter(|(_, use_it, _, _, _)| use_it.is_active())
            .map(|(remote, _, p, rec, co)| CloudCfg {
                remote: remote.clone(),
                path: p.text().trim().trim_matches('/').to_string(),
                copy_only: co.is_active(),
                record: rec.is_active(),
            })
            .collect();
        if chosen.iter().any(|c| c.path.is_empty()) {
            return u.error("Choose a folder in every cloud you ticked.");
        }
        let id = format!("oort-{}", slug(&label));
        let f = SharedFolder {
            id: id.clone(),
            label: label.clone(),
            local_path: local.clone(),
            devices: dev_checks
                .borrow()
                .iter()
                .filter(|(_, c)| c.is_active())
                .map(|(p, _)| p.clone())
                .collect(),
            clouds: chosen,
            first_run_done: false,
            backup_id: None,
            snapshots: snaps.is_active(),
        };
        if let Err(e) = f.validate() {
            return u.error(&format!("{e}"));
        }
        if let Err(e) = sharedcfg::check_own_folder(std::path::Path::new(&f.local_path)) {
            return u.error(&format!("{e}"));
        }
        dlg.close();
        let fc = f.clone();
        with_engine(&u, move |u, d| {
            let ctl = d.ctl();
            let created = ctl
                .create_shared_folder(&fc.id, &fc.label, std::path::Path::new(&fc.local_path))
                .and_then(|_| {
                    fc.devices
                        .iter()
                        .try_for_each(|dev| ctl.share_folder_with(&fc.id, dev))
                });
            if let Err(e) = created {
                return u.error(&format!("Could not set up the folder: {e:#}"));
            }
            let mut all = sharedcfg::load().unwrap_or_default();
            all.retain(|x| x.id != fc.id);
            all.push(fc.clone());
            if let Err(e) = sharedcfg::save(&all) {
                return u.error(&format!("Could not save: {e:#}"));
            }
            refresh(u);
            if fc.clouds.is_empty() {
                let mut all = sharedcfg::load().unwrap_or_default();
                if let Some(x) = all.iter_mut().find(|x| x.id == fc.id) {
                    x.first_run_done = true;
                }
                let _ = sharedcfg::save(&all);
                refresh(u);
            } else {
                first_run_dialog(u, &fc.id);
            }
        });
    });
    dialog.present(Some(&ui.window));
}

fn slug(s: &str) -> String {
    let t: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    t.trim_matches('-').chars().take(40).collect()
}

/// The first run: preview (rclone's own check against the copy of record), the choice about files
/// only on this device, then Start (snapshot first if a backup covers the folder, then the run).
fn first_run_dialog(ui: &Rc<Ui>, id: &str) {
    let Some(f) = find(id) else { return };
    let rcd = match ui.ensure_rcd() {
        Ok(r) => r,
        Err(e) => return ui.error(&format!("{e}")),
    };
    let port = esp_core::engine::RcPort(rcd.port());
    set_status(ui, id, "Comparing with the copy of record\u{2026}");
    let (tx, rx) = async_channel::bounded(1);
    let fc = f.clone();
    std::thread::spawn(move || {
        let stamp = esp_core::updater::stamp_now();
        let caps = |fs: &str| esp_core::cloudlink::caps_at(&port, fs);
        let r = (|| -> anyhow::Result<_> {
            for c in &fc.clouds {
                let caps = esp_core::cloudlink::caps_at(&port, &c.fs())?;
                if let Some(why) = esp_core::cloudlink::refuse_reason(&caps) {
                    anyhow::bail!("{}: {why}", c.fs());
                }
            }
            sharedcfg::ensure_access_markers(&port, &fc)?;
            let links = sharedcfg::links_for(&fc, &caps, &stamp)?;
            let p = esp_core::firstrun::preview(&port, &links[0].0)?;
            // Where daily snapshots would go, shown before anything is created.
            let place = sharedcfg::snapshot_place(&port, &fc)?;
            Ok((p, place, stamp))
        })();
        let _ = tx.send_blocking(r.map_err(|e| format!("{e:#}")));
    });
    let u = ui.clone();
    glib::spawn_future_local(async move {
        let (p, place, stamp) = match rx.recv().await {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                return set_status(&u, &f.id, &format!("Cannot start: {}", first_line(&e)))
            }
            Err(_) => return,
        };
        set_status(&u, &f.id, "First run needed");
        present_preview(&u, f, p, place, stamp);
    });
}

fn present_preview(
    ui: &Rc<Ui>,
    f: SharedFolder,
    p: esp_core::firstrun::Preview,
    place: sharedcfg::SnapshotPlace,
    stamp: String,
) {
    let record = f
        .clouds_in_order()
        .first()
        .map(|c| c.fs())
        .unwrap_or_default();
    let n = |k: usize| {
        if k == 1 {
            "1 file".to_string()
        } else {
            format!("{k} files")
        }
    };
    let summary = format!(
        "Come down from {record}: {}\nOn both sides but different (the newer wins, the other is kept \
         in its archive): {}\nAlready the same: {}\nOnly on this computer (choose below): {}\n\nAny \
         other clouds are then made to match, keeping anything they replace. Nothing is deleted.",
        n(p.only_cloud.len()),
        n(p.differ.len()),
        n(p.same),
        n(p.only_here.len())
    );
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);
    let checks: Rc<RefCell<Vec<(String, gtk::CheckButton)>>> = Rc::new(RefCell::new(Vec::new()));
    for name in p.only_here.iter().take(500) {
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(name).as_str())
            .subtitle("Upload")
            .build();
        let c = gtk::CheckButton::new();
        c.set_active(true);
        let sub = row.clone();
        c.connect_toggled(move |c| {
            sub.set_subtitle(if c.is_active() {
                "Upload"
            } else {
                "Set aside (kept, not uploaded)"
            })
        });
        row.add_prefix(&c);
        row.set_activatable_widget(Some(&c));
        list.append(&row);
        checks.borrow_mut().push((name.clone(), c));
    }
    let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
    let s = gtk::Label::new(Some(&summary));
    s.set_wrap(true);
    s.set_xalign(0.0);
    body.append(&s);
    if !p.only_here.is_empty() {
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_min_content_height(260);
        scroll.set_child(Some(&list));
        body.append(&scroll);
    }
    // Daily snapshots: say exactly where they will be kept before anything is created, and let the
    // person decline (rev 6.7.2). Inside the folder only when the copy of record is a whole bucket.
    let snap_list = gtk::ListBox::new();
    snap_list.add_css_class("boxed-list");
    snap_list.set_selection_mode(gtk::SelectionMode::None);
    let mut where_ = if place.inside {
        format!(
            "Kept in {} (inside this folder, because this cloud folder is a whole bucket)",
            place.repo.display()
        )
    } else {
        format!("Kept in {}", place.repo.display())
    };
    if place.may_create_bucket {
        where_.push_str(". On this storage, this may create a new top-level bucket.");
    }
    let snap = adw::SwitchRow::builder()
        .title("Daily snapshots (30 daily, then 52 weekly)")
        .subtitle(glib::markup_escape_text(&where_).as_str())
        .active(f.snapshots && !place.inside)
        .build();
    snap_list.append(&snap);
    body.append(&snap_list);
    let dialog = adw::AlertDialog::new(Some(&format!("First run for \"{}\"", f.label)), None);
    dialog.set_extra_child(Some(&body));
    dialog.add_response("cancel", "Not now");
    dialog.add_response("start", "Start");
    dialog.set_response_appearance("start", adw::ResponseAppearance::Suggested);
    let u = ui.clone();
    dialog.connect_response(None, move |_, r| {
        if r != "start" {
            return;
        }
        let aside: Vec<String> = checks
            .borrow()
            .iter()
            .filter(|(_, c)| !c.is_active())
            .map(|(n, _)| n.clone())
            .collect();
        let mut f = f.clone();
        if f.snapshots != snap.is_active() {
            f.snapshots = snap.is_active();
            let mut all = sharedcfg::load().unwrap_or_default();
            if let Some(x) = all.iter_mut().find(|x| x.id == f.id) {
                x.snapshots = f.snapshots;
            }
            let _ = sharedcfg::save(&all);
        }
        start_first_run(&u, f, aside, stamp.clone());
    });
    dialog.present(Some(&ui.window));
}

fn start_first_run(ui: &Rc<Ui>, f: SharedFolder, aside: Vec<String>, stamp: String) {
    let rcd = match ui.ensure_rcd() {
        Ok(r) => r,
        Err(e) => return ui.error(&format!("{e}")),
    };
    let Some(d) = ui.syncthingd.borrow().as_ref().cloned() else {
        return ui.error("The sync engine is not running yet; try again in a moment.");
    };
    let (port, (me_id, me_name)) = (esp_core::engine::RcPort(rcd.port()), me(&d));
    // A backup that covers this folder takes a snapshot first (design step 8a).
    let backup = esp_core::load_backups()
        .unwrap_or_default()
        .into_iter()
        .find(|b| {
            b.sources.iter().any(|s| {
                // Whole path parts, so a backup of "/home/me/Test2" never counts for "Test".
                let (src, here) = (std::path::Path::new(s), std::path::Path::new(&f.local_path));
                here.starts_with(src) || src.starts_with(here)
            })
        });
    set_status(ui, &f.id, "First run in progress\u{2026}");
    let (tx, rx) = async_channel::bounded(1);
    let fc = f.clone();
    std::thread::spawn(move || {
        let r = (|| -> anyhow::Result<(esp_core::firstrun::FirstRunReport, Option<std::path::PathBuf>)> {
            let mut sheet = None;
            let mut backup = backup;
            if backup.is_none() && fc.snapshots {
                let (job, s) = sharedcfg::create_snapshot_backup(&port, &fc)?;
                sheet = s;
                backup = Some(job);
            }
            if let Some(b) = &backup {
                esp_core::backups::run_backup(b, |_| {}).map_err(|e| {
                    anyhow::anyhow!(
                        "the snapshot before the first run (backup \"{}\") failed: {e:#}",
                        b.name
                    )
                })?;
            }
            let caps = |fs: &str| esp_core::cloudlink::caps_at(&port, fs);
            let links = sharedcfg::links_for(&fc, &caps, &stamp)?;
            let mut links = links.into_iter().map(|(l, m, _)| (l, m));
            let (record, record_mode) = links
                .next()
                .ok_or_else(|| anyhow::anyhow!("this folder has no copy of record"))?;
            let others: Vec<_> = links.collect();
            let rep = esp_core::firstrun::run_first(
                &port,
                (&record, record_mode),
                &others,
                &aside,
                &stamp,
            )?;
            // Take the lease for every cloud so this computer is the updater.
            let scratch = sharedcfg::state_dir(&fc.id)?.join("scratch");
            let all: Vec<_> = std::iter::once(record)
                .chain(others.into_iter().map(|(l, _)| l))
                .collect();
            for r in esp_core::updater::hand_over(
                &port,
                &all,
                (&me_id, &me_name),
                &scratch,
                Duration::from_secs(10),
            ) {
                r?;
            }
            Ok((rep, sheet))
        })();
        let _ = tx.send_blocking(r.map_err(|e| format!("{e:#}")));
    });
    let u = ui.clone();
    glib::spawn_future_local(async move {
        match rx.recv().await {
            Ok(Ok((rep, sheet))) => {
                let mut all = sharedcfg::load().unwrap_or_default();
                if let Some(x) = all.iter_mut().find(|x| x.id == f.id) {
                    x.first_run_done = true;
                }
                if let Some(path) = sheet {
                    u.toast(&format!(
                        "Snapshot recovery sheet saved: {}",
                        path.display()
                    ));
                    crate::backups::refresh(&u);
                }
                let _ = sharedcfg::save(&all);
                // Now that nothing local is pending a choice, a receive-only join may promote.
                if let Some(d) = u.syncthingd.borrow().as_ref() {
                    if let Ok(esp_core::shared::JoinState::Choose { .. }) =
                        d.ctl().advance_join(&f.id)
                    {
                        let _ = d.ctl().accept_local_and_promote(&f.id);
                    }
                }
                let msg = if rep.still_differ.is_empty() {
                    "First run done: every copy matches".to_string()
                } else {
                    format!(
                        "First run done; {} files differ only in content and are kept both ways",
                        rep.still_differ.iter().map(|(_, v)| v.len()).sum::<usize>()
                    )
                };
                esp_core::diag::info(format!("shared {}: first run done ({msg})", f.id));
                set_status(&u, &f.id, &msg);
                start_service(&u);
            }
            Ok(Err(e)) => {
                esp_core::diag::error(format!("shared {} first run: {e}", f.id));
                set_status(&u, &f.id, &format!("First run stopped: {}", first_line(&e)));
            }
            Err(_) => {}
        }
    });
}
