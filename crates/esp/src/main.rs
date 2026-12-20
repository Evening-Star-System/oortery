//! Oortery: a mission control for all your data.
//!
//! A native GTK4 + libadwaita shell over esp-core. Overview with a live data
//! constellation, a Remotes page from the real rclone config, and an add-remote flow
//! that spans every backend rclone can reach.

mod about;
mod activity;
mod add_remote;
mod backups;
mod constellation;
mod diagnostics;
mod folder_browser;
mod help;
mod lockscreen;
mod mounts;
mod notify;
mod peers;
mod prefs;
mod quit;
mod shared;
mod spinner;
mod syncs;
mod tray;

use adw::prelude::*;
use gtk::{gdk, glib};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const APP_ID: &str = "app.eveningstar.Oortery";

/// Set when launched with `--background` (the autostart entry does this): start hidden, with no
/// window popping up at login. Only actually hides when "Keep running in the background" is on.
static START_BACKGROUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Shared, refreshable UI handles passed to dialogs and refresh logic.
pub struct Ui {
    pub window: adw::ApplicationWindow,
    pub toasts: adw::ToastOverlay,
    /// The window's real content (sidebar + main area), shown once the app is unlocked.
    pub split: adw::OverlaySplitView,
    pub providers: Vec<esp_core::Provider>,
    pub remotes_list: gtk::ListBox,
    pub remotes_count: gtk::Label,
    pub node_count: Rc<Cell<usize>>,
    pub syncs_list: gtk::ListBox,
    pub mounts_list: gtk::ListBox,
    pub backups_list: gtk::ListBox,
    pub activity_list: gtk::ListBox,
    pub activity_speed: gtk::Label,
    pub activity_summary: activity::Summary,
    pub active_label: gtk::Label,
    // Overview health banner + freshness/coverage tiles (status-first, per the dashboard research).
    pub health_banner: gtk::Box,
    pub health_icon: gtk::Image,
    pub health_text: gtk::Label,
    pub health_sub: gtk::Label,
    pub last_backup_label: gtk::Label,
    pub coverage_label: gtk::Label,
    pub overview_onboarding: gtk::Box,
    pub overview_tiles: gtk::FlowBox,
    /// The operations daemon, started lazily the first time a job runs.
    pub rcd: RefCell<Option<Rc<esp_core::Rcd>>>,
    /// The P2P (Syncthing) daemon, started lazily the first time the Peers page is opened.
    pub syncthingd: RefCell<Option<Rc<esp_core::Syncthingd>>>,
    /// Peers page handles, populated once the daemon is up.
    pub peers_list: gtk::ListBox,
    pub peers_id: gtk::Label,
    pub peers_qr: gtk::DrawingArea,
    pub peers_started: Cell<bool>,
    /// Shared folders page list and the service state (runs, watcher, status).
    pub shared_list: gtk::ListBox,
    pub shared: shared::SharedState,
    /// Number of jobs currently running (drives the Overview stat).
    pub active_syncs: Rc<Cell<usize>>,
    /// Monotonic counter so each run gets a fresh stats group.
    pub run_seq: Cell<u64>,
    /// Live-sync filesystem watcher (watches Live jobs' local sources), rebuilt when jobs change.
    pub live_watcher: RefCell<Option<esp_core::watch::LiveWatcher>>,
    /// Receiver the live watcher emits changed job ids on; drained by a glib poll.
    pub live_rx: RefCell<Option<std::sync::mpsc::Receiver<String>>>,
    /// Job ids with a detached (scheduled or live) run in flight, so a run never overlaps itself.
    pub running_jobs: RefCell<std::collections::HashSet<String>>,
    /// Number of backups currently running, so the Backups list is only rebuilt when idle (rebuilding
    /// a running backup's row would re-enable its Run button and allow a duplicate restic run).
    pub active_backups: Cell<usize>,
    /// Set once a real quit has begun: no daemon may be started after this point.
    pub shutting_down: Cell<bool>,
    /// The "Still uploading" dialog is showing (so a second Quit does not stack another).
    pub quit_dialog_open: Cell<bool>,
    /// The user chose Finish in Background with background mode off: quit when uploads drain.
    pub quit_waiting: Cell<bool>,
    /// A pending-uploads watcher is running (at most one).
    pub watching: Cell<bool>,
    /// The logout inhibit held while uploads are pending.
    pub inhibit_cookie: Cell<Option<u32>>,
    /// The VFS cache root for this session's engine: Oortery's own once a clean quit has switched it,
    /// else None (rclone's default). Read once at start, never changed while the app runs.
    pub cache_root: Option<std::path::PathBuf>,
}

impl Ui {
    pub fn toast(&self, msg: &str) {
        esp_core::diag::info(msg);
        self.toasts.add_toast(adw::Toast::new(msg));
    }

    /// A failure message: recorded at Error level in the diagnostics log (which the user can copy or
    /// save to send us) and shown with a longer, more noticeable toast so it is not missed.
    pub fn error(&self, msg: &str) {
        esp_core::diag::error(msg);
        let t = adw::Toast::new(msg);
        t.set_timeout(8);
        self.toasts.add_toast(t);
    }

    /// A hard failure that leaves the user stuck: shown as a dialog that stays until dismissed and
    /// sits in the accessibility tree (so a screen reader announces it and a distracted user does
    /// not miss it, unlike a toast that fades). Also logged. Use for failures the user must know
    /// about to proceed (the engine would not start, a mount failed), not for light validation.
    pub fn fail(&self, title: &str, msg: &str) {
        esp_core::diag::error(format!("{title}: {msg}"));
        let dialog = adw::AlertDialog::new(Some(title), Some(msg));
        dialog.add_response("ok", "OK");
        dialog.set_default_response(Some("ok"));
        dialog.present(Some(&self.window));
    }

    /// The shared operations daemon, starting it on first use.
    pub fn ensure_rcd(&self) -> anyhow::Result<Rc<esp_core::Rcd>> {
        if self.shutting_down.get() {
            anyhow::bail!("Oortery is closing");
        }
        if let Some(rcd) = self.rcd.borrow().as_ref() {
            return Ok(rcd.clone());
        }
        let opts = esp_core::RcdOpts {
            cache_dir: self.cache_root.clone(),
            log_dir: esp_core::rclonelog::log_dir(),
            extra_args: Vec::new(),
        };
        let rcd = Rc::new(esp_core::Rcd::start_with(&opts)?);
        // Never run against an unexpected cache root: rclone must confirm the one it was given.
        if let Some(want) = &self.cache_root {
            let got = rcd.reported_cache_dir();
            if got.as_deref() != Some(want.to_string_lossy().as_ref()) {
                drop(rcd);
                anyhow::bail!(
                    "the engine reported its upload cache at {} instead of {}",
                    got.unwrap_or_else(|| "an unknown place".into()),
                    want.display()
                );
            }
        }
        *self.rcd.borrow_mut() = Some(rcd.clone());
        Ok(rcd)
    }

    /// Start (or reuse) the P2P (Syncthing) daemon. Started lazily so Oortery does not run it
    /// unless the user actually opens Peers.
    pub fn ensure_syncthingd(&self) -> anyhow::Result<Rc<esp_core::Syncthingd>> {
        if let Some(d) = self.syncthingd.borrow().as_ref() {
            return Ok(d.clone());
        }
        let d = Rc::new(esp_core::Syncthingd::start()?);
        *self.syncthingd.borrow_mut() = Some(d.clone());
        Ok(d)
    }

    /// After a job failed to start: forget the cached daemon ONLY if it really stopped answering, so
    /// a job error (a refused Mirror, a bad path) never takes every mount and upload down with it.
    /// The check runs off the UI thread.
    pub fn forget_rcd_if_dead(self: &Rc<Self>, rcd: &Rc<esp_core::Rcd>) {
        let port = rcd.port();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let alive = esp_core::engine::is_alive(port);
            let _ = tx.send_blocking(alive);
        });
        let (ui, rcd) = (self.clone(), rcd.clone());
        glib::spawn_future_local(async move {
            if let Ok(false) = rx.recv().await {
                let same = ui
                    .rcd
                    .borrow()
                    .as_ref()
                    .is_some_and(|cur| Rc::ptr_eq(cur, &rcd));
                if same {
                    esp_core::diag::error(
                        "The engine stopped answering; it will restart on next use",
                    );
                    *ui.rcd.borrow_mut() = None;
                }
            }
        });
    }

    /// Reflect the running-job count in the Overview stat.
    pub fn refresh_active_count(&self) {
        self.active_label
            .set_text(&self.active_syncs.get().to_string());
    }
}

/// Re-read the rclone config and update the remotes list, the stat count, and the
/// constellation node count (the hero redraws itself every frame).
pub fn refresh(ui: &Rc<Ui>) {
    let remotes = esp_core::list_remotes().unwrap_or_default();
    while let Some(child) = ui.remotes_list.first_child() {
        ui.remotes_list.remove(&child);
    }
    if remotes.is_empty() {
        let row = adw::ActionRow::builder()
            .title("No remotes yet")
            .css_classes(["empty-row"])
            .subtitle("Click + to connect your first backend.")
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("network-server-symbolic"));
        ui.remotes_list.append(&row);
    } else {
        for r in &remotes {
            let row = adw::ActionRow::builder()
                .title(&r.name)
                .subtitle(esp_core::backend_label(&r.backend))
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("folder-remote-symbolic"));
            let tag = gtk::Label::new(Some(&r.backend));
            tag.add_css_class("dim");
            tag.add_css_class("caption");
            row.add_suffix(&tag);
            // Edit this remote's settings (prefilled form, saved with rclone config update).
            // Reconnect: re-sign-in a remote whose token or login went stale, without losing it.
            let reconnect = icon_button("view-refresh-symbolic", "Reconnect (sign in again)");
            reconnect.set_valign(gtk::Align::Center);
            reconnect.add_css_class("flat");
            let (ui_rc, name_rc, backend_rc) = (ui.clone(), r.name.clone(), r.backend.clone());
            reconnect.connect_clicked(move |_| {
                add_remote::reconnect(&ui_rc, &name_rc, &backend_rc);
            });
            row.add_suffix(&reconnect);

            let edit = icon_button("document-edit-symbolic", "Edit this remote");
            edit.set_valign(gtk::Align::Center);
            edit.add_css_class("flat");
            let (ui_e, name_e) = (ui.clone(), r.name.clone());
            edit.connect_clicked(move |_| add_remote::present_edit(&ui_e, &name_e));
            row.add_suffix(&edit);
            // Remove this remote (its connection config only; never the files in the cloud).
            let remove = icon_button("user-trash-symbolic", "Remove this remote");
            remove.set_valign(gtk::Align::Center);
            remove.add_css_class("flat");
            let (ui_r, name_r) = (ui.clone(), r.name.clone());
            remove.connect_clicked(move |_| {
                mounts::confirm_remove_remote(&ui_r, &name_r);
            });
            row.add_suffix(&remove);
            ui.remotes_list.append(&row);
        }
    }
    ui.remotes_count.set_text(&remotes.len().to_string());
    ui.node_count.set(remotes.len().max(6));
    update_overview(ui);
}

/// Refresh every page that reflects remotes, so adding or removing one updates the whole app
/// (Remotes, Mounts, Syncs, Backups, Overview) in one call, not just the page you are on.
pub fn refresh_all(ui: &Rc<Ui>) {
    refresh(ui);
    mounts::refresh(ui);
    syncs::refresh(ui);
    backups::refresh(ui);
}

/// Recompute the Overview health verdict and freshness/coverage tiles from the (cheap, local)
/// protection summary. Called whenever remotes, syncs, or backups change. Status-first, per the
/// dashboard research: one "are we OK?" signal, named issues, semantic colour plus an icon.
pub fn update_overview(ui: &Rc<Ui>) {
    let s = esp_core::summary();

    for class in ["healthy", "attention", "firstrun"] {
        ui.health_banner.remove_css_class(class);
    }
    let (class, icon) = match s.health {
        esp_core::Health::Healthy => ("healthy", "emblem-ok-symbolic"),
        esp_core::Health::Attention => ("attention", "dialog-warning-symbolic"),
        esp_core::Health::FirstRun => ("firstrun", "weather-clear-night-symbolic"),
    };
    ui.health_banner.add_css_class(class);
    ui.health_icon.set_icon_name(Some(icon));
    ui.health_text.set_text(&s.headline);

    // First run shows the welcome launcher; once set up, the actionable tiles.
    let first = s.health == esp_core::Health::FirstRun;
    ui.overview_onboarding.set_visible(first);
    ui.overview_tiles.set_visible(!first);

    // Secondary line: freshness when we have it, else gentle guidance.
    let sub = match s.newest_backup_age {
        Some(age) => format!("Last backup {}", esp_core::ago(age)),
        None if s.backups > 0 => "No backups have run yet".to_string(),
        None => "Your data is not backed up yet".to_string(),
    };
    ui.health_sub.set_text(&sub);

    // Tiles.
    ui.last_backup_label.set_text(
        &s.newest_backup_age
            .map(esp_core::ago)
            .unwrap_or_else(|| "never".to_string()),
    );
    ui.coverage_label
        .set_text(&format!("{}/{}", s.backups_run, s.backups));
}

/// Prepend this executable's own directory to PATH, so a bundled rclone/restic (shipped beside
/// the binary in a Flatpak/AppImage) is found even when the launcher leaves it off PATH.
/// A sensible default folder for saving or exporting a file: the user's Downloads if it exists,
/// otherwise their home. OS-aware via `esp_core::home_dir`.
pub fn default_save_dir() -> Option<std::path::PathBuf> {
    let home = esp_core::home_dir()?;
    let downloads = home.join("Downloads");
    Some(if downloads.is_dir() { downloads } else { home })
}

/// An icon-only button that a screen reader can announce: the tooltip (what a sighted user sees on
/// hover) and the accessible Label (what Orca reads) carry the same words. GTK maps a tooltip only
/// to the accessible *description*, not the *name*, so an icon button with just a tooltip reads as a
/// bare "button" - use this for every icon-only button so each per-row action is distinguishable.
pub(crate) fn icon_button(icon: &str, label: &str) -> gtk::Button {
    let b = gtk::Button::from_icon_name(icon);
    b.set_tooltip_text(Some(label));
    b.update_property(&[gtk::accessible::Property::Label(label)]);
    b
}

fn prefer_bundled_tools() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let mut paths = vec![dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        std::env::set_var("PATH", joined);
    }
}

/// Read a headless test aid (an `ESP_*` env var), but ONLY in a debug build. In a release build
/// (the shipped AppImage) this always returns `None`, so the aids cannot be driven from the
/// ambient environment: `ESP_NO_LOCK` can never bypass the app lock and no `*_AUTORUN` can fire.
/// Dev and the Xvfb verification run debug builds, where the aids keep working.
#[cfg(debug_assertions)]
pub(crate) fn aid(name: &str) -> Option<String> {
    std::env::var(name).ok()
}
#[cfg(not(debug_assertions))]
pub(crate) fn aid(_name: &str) -> Option<String> {
    None
}

fn main() -> glib::ExitCode {
    // Find our bundled rclone and restic. In a Flatpak/AppImage they sit next to this binary,
    // but the launcher does not put that dir on PATH, so on a machine with no system rclone the
    // app would see zero providers and no backups. Prepend our own directory so the bundled
    // tools win (and are found at all). Harmless in dev, where system tools stay reachable.
    prefer_bundled_tools();

    // Oortery always wears its night sky. Clear any inherited GTK_THEME (an AppImage launcher,
    // or a user's shell) before GTK starts, so nothing overrides our forced dark scheme.
    std::env::remove_var("GTK_THEME");

    // Start a fresh diagnostics log for this session (local only, never transmitted).
    esp_core::diag::start_session();
    esp_core::diag::info("Oortery started");

    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|_| {
        // Oortery lives in a night sky: force the dark scheme so the look is consistent.
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);
        // Use our own icon (the static evening-star glyph) for the window, taskbar, and Activities,
        // so it is not left to app-id/theme matching that can miss on some setups.
        gtk::Window::set_default_icon_name(APP_ID);
        // On Wayland, set_default_icon_name has no effect: the compositor shows a window's icon by
        // matching its app-id to an INSTALLED desktop entry, which a bare AppImage does not have, so
        // the user sees a generic placeholder. Self-install a menu entry + icon so the real icon
        // appears (and Oortery joins the app menu). Best-effort, AppImage-only.
        esp_core::desktop::install_launcher();
        // No mounts are live at startup (they end with the session), so clear any sidebar
        // bookmarks a prior crash may have left pointing at now-empty mountpoints.
        esp_core::desktop::prune_places();
        load_css();
    });
    // Relaunching Oortery while it runs in the background re-shows the existing window instead of
    // building a second one, so "reopen" works on every desktop (click the app again).
    app.connect_activate(|app| {
        if let Some(win) = app.windows().first() {
            win.set_visible(true);
            win.present();
        } else {
            build_ui(app);
        }
    });
    // Pull out our own `--background` flag (so GApplication does not try to treat it as a file),
    // remember it, and run with the rest.
    let args: Vec<String> = std::env::args().collect();
    let background = args.iter().any(|a| a == "--background");
    START_BACKGROUND.store(background, std::sync::atomic::Ordering::Relaxed);
    let forwarded: Vec<String> = args.into_iter().filter(|a| a != "--background").collect();
    app.run_with_args(&forwarded)
}

fn load_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(
        "
        /* Evening Star palette: periwinkle for text accents, violet for actions. */
        @define-color accent_color #b4baff;
        @define-color accent_bg_color #6d5cf0;
        @define-color accent_fg_color #ffffff;

        /* One night sky everywhere: libadwaita's named colours (1.5) recoloured once, so the
           sidebar, popups, dialogs and cards all belong to the same palette, never stock grey. */
        @define-color sidebar_bg_color #100e20;
        @define-color sidebar_backdrop_color #100e20;
        @define-color sidebar_fg_color #ecebf5;
        @define-color headerbar_bg_color #120f24;
        @define-color headerbar_backdrop_color #120f24;
        @define-color popover_bg_color #1c1836;
        @define-color popover_fg_color #eeecfa;
        @define-color dialog_bg_color #161330;
        @define-color dialog_fg_color #eeecfa;
        @define-color card_bg_color alpha(#ffffff, 0.04);

        /* The whole app sits in a night sky: a deep indigo-violet base with a soft glow
           bleeding down from the top, so every page feels celestial, not just the hero. */
        window {
          background-color: #0d0b1a;
          background-image: radial-gradient(900px 520px at 50% -8%, alpha(#312a66, 0.70), transparent 72%),
                            radial-gradient(1100px 560px at 50% 112%, alpha(#2a1f4d, 0.45), transparent 70%);
        }
        /* The whole sidebar column is one tone, footer included. */
        .navigation-sidebar { background: transparent; }
        .maker-link { font-size: 0.85rem; opacity: 0.85; padding: 4px 10px; }
        .maker-link:hover { opacity: 1; }

        /* Page titles: large and clear (Apple's large-title idea, GNOME title scale). */
        .page-title { font-size: 1.55rem; font-weight: 800; letter-spacing: -0.01em; }

        /* Secondary text one step larger and brighter, for older eyes. */
        row .subtitle { font-size: 0.92rem; opacity: 0.78; }

        /* Help popups: a deep indigo card with a soft periwinkle edge. */
        popover > contents { border-radius: 14px; }
        popover.help-card > contents {
          background: linear-gradient(to bottom, #241e48, #1a1634);
          border: 1px solid alpha(@accent_color, 0.28);
          border-radius: 16px;
          box-shadow: 0 10px 36px alpha(#000000, 0.55), 0 0 0 1px alpha(#000000, 0.25);
        }
        popover.help-card > arrow { background: #241e48; border-color: alpha(@accent_color, 0.28); }
        .help-title { color: @accent_color; font-weight: 800; font-size: 1.12rem; }
        .help-text { font-size: 1.0rem; line-height: 1.35; color: #e8e6f6; }

        /* Notices and tooltips in the same sky. */
        toast { background: #221d44; color: #f2f0fc; border: 1px solid alpha(@accent_color, 0.25);
                border-radius: 14px; box-shadow: 0 8px 28px alpha(#000000, 0.5); }
        tooltip.background { background: #221d44; color: #f2f0fc;
                             border: 1px solid alpha(@accent_color, 0.22); border-radius: 10px; }

        /* Keyboard focus is easy to see. */
        *:focus-visible { outline-color: alpha(@accent_color, 0.8); }

        /* Empty pages look intentional: a calm, roomier row with a tinted icon. */
        row.empty-row { min-height: 72px; }
        row.empty-row image { color: @accent_color; -gtk-icon-size: 24px; }
        row.empty-row label.title { font-weight: 700; }
        headerbar { background: alpha(#0c0a18, 0.72); box-shadow: none; }

        .hero { border-radius: 18px; }
        /* Peers: a white card for the QR (so a phone camera reads it) and a bordered chip for the code. */
        .qr-card { background: #ffffff; border-radius: 16px; padding: 12px; }
        .code-chip { background: alpha(#b4baff, 0.08); border: 1px solid alpha(#b4baff, 0.22);
                     border-radius: 12px; padding: 6px 8px 6px 12px; }
        .dim { opacity: 0.72; }

        /* The 'are we OK?' banner. Status is carried by an icon AND a tinted left edge + glow,
           never colour alone. Periwinkle is the brand accent, so red/amber stay free for alerts. */
        .health-banner { padding: 16px 20px; border-radius: 16px;
                         border: 1px solid alpha(@accent_color, 0.12);
                         border-left: 4px solid alpha(@accent_color, 0.5);
                         background: linear-gradient(to right, alpha(#8a7cf0, 0.10), alpha(#ffffff, 0.02)); }
        .health-banner.healthy  { border-left-color: #4fd196;
                         background: linear-gradient(to right, alpha(#2fbf7f, 0.16), alpha(#ffffff, 0.02)); }
        .health-banner.healthy image { color: #6fe3ad; }
        .health-banner.attention { border-left-color: #f0b94f;
                         background: linear-gradient(to right, alpha(#f0a84f, 0.18), alpha(#ffffff, 0.02)); }
        .health-banner.attention image { color: #ffcf7a; }
        .health-banner.firstrun image { color: @accent_color; }

        /* Stat cards: a faint top-lit glass panel with a periwinkle edge. */
        .stat-card { padding: 18px 22px; min-width: 150px; border-radius: 16px;
                     background: linear-gradient(to bottom, alpha(#ffffff, 0.06), alpha(#8a7cf0, 0.03));
                     border: 1px solid alpha(@accent_color, 0.12); }
        .stat-number { font-size: 2.3rem; font-weight: 800; }
        .stat-caption { opacity: 0.72; font-size: 0.82rem; letter-spacing: 0.04em; }
        .stat-accent { color: @accent_color; }
        /* Overview tiles open their page: show it on hover and press. */
        .overview-tiles > flowboxchild:hover .stat-card {
                     background: linear-gradient(to bottom, alpha(#ffffff, 0.10), alpha(#8a7cf0, 0.07));
                     border-color: alpha(@accent_color, 0.35); }
        .overview-tiles > flowboxchild:active .stat-card { background: alpha(@accent_color, 0.12); }

        /* Selected nav reads as a soft periwinkle pill. */
        row.nav { border-radius: 10px; margin: 1px 6px; }
        row.nav:selected { background: alpha(@accent_color, 0.16); color: #ffffff; }

        /* Primary actions glow like the evening star. */
        button.suggested-action {
          background: linear-gradient(to bottom, #7d6ef7, #5d4fe0);
          color: #ffffff; border: none;
          box-shadow: 0 1px 10px alpha(#6d5cf0, 0.45);
        }
        button.suggested-action:hover {
          background: linear-gradient(to bottom, #8a7cff, #6a5ce8);
          box-shadow: 0 1px 14px alpha(#7d6ef7, 0.60);
        }

        .badge { font-size: 0.72rem; font-weight: 700; letter-spacing: 0.03em;
                 padding: 2px 9px; border-radius: 9px; background: alpha(@accent_color, 0.16);
                 color: @accent_color; }
        .badge.danger { background: alpha(@destructive_color, 0.18); color: @destructive_color; }

        /* Boxed lists as faint glass so content floats on the sky. */
        .boxed-list { background: alpha(#ffffff, 0.03); border: 1px solid alpha(@accent_color, 0.08); }
        ",
    );
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

/// Run scheduled syncs and backups that have come due, while the app is open. Ticks once a
/// minute; reloads from disk each tick (picking up edits), and writes `last_run` back on a
/// fresh load so it never clobbers a job the user just added or edited.
fn start_scheduler(ui: &Rc<Ui>) {
    let ui = ui.clone();
    glib::timeout_add_local(std::time::Duration::from_secs(60), move || {
        let now = esp_core::now_unix();

        let jobs = esp_core::load_jobs().unwrap_or_default();
        let due: Vec<_> = jobs
            .iter()
            .filter(|j| j.schedule.is_due_at(j.at, j.last_run, now))
            .cloned()
            .collect();
        if !due.is_empty() {
            for j in &due {
                syncs::run_detached(&ui, j);
            }
            let ids: Vec<&str> = due.iter().map(|j| j.id.as_str()).collect();
            let mut fresh = esp_core::load_jobs().unwrap_or_default();
            for j in &mut fresh {
                if ids.contains(&j.id.as_str()) {
                    j.last_run = Some(now);
                }
            }
            let _ = esp_core::save_jobs(&fresh);
            syncs::refresh(&ui);
        }

        let backups = esp_core::load_backups().unwrap_or_default();
        let bdue: Vec<_> = backups
            .iter()
            .filter(|b| b.schedule.is_due_at(b.at, b.last_run, now))
            .cloned()
            .collect();
        if !bdue.is_empty() {
            for b in &bdue {
                backups::run_detached(&ui, b);
            }
            let ids: Vec<&str> = bdue.iter().map(|b| b.id.as_str()).collect();
            let mut fresh = esp_core::load_backups().unwrap_or_default();
            for b in &mut fresh {
                if ids.contains(&b.id.as_str()) {
                    b.last_run = Some(now);
                }
            }
            let _ = esp_core::save_backups(&fresh);
            backups::refresh(&ui);
        }

        glib::ControlFlow::Continue
    });
}

struct PageDef {
    name: &'static str,
    title: &'static str,
    icon: &'static str,
}

const PAGES: &[PageDef] = &[
    PageDef {
        name: "overview",
        title: "Overview",
        icon: "view-grid-symbolic",
    },
    PageDef {
        name: "remotes",
        title: "Remotes",
        icon: "network-server-symbolic",
    },
    PageDef {
        name: "syncs",
        title: "Syncs",
        icon: "emblem-synchronizing-symbolic",
    },
    PageDef {
        name: "mounts",
        title: "Mounts",
        icon: "folder-symbolic",
    },
    PageDef {
        name: "shared",
        title: "Shared folders",
        icon: "folder-remote-symbolic",
    },
    PageDef {
        name: "peers",
        title: "Peers",
        icon: "network-wireless-symbolic",
    },
    PageDef {
        name: "backups",
        title: "Backups",
        icon: "drive-harddisk-symbolic",
    },
    PageDef {
        name: "activity",
        title: "Activity",
        icon: "document-open-recent-symbolic",
    },
];

fn build_ui(app: &adw::Application) {
    let providers = esp_core::list_providers().unwrap_or_default();
    let node_count = Rc::new(Cell::new(6usize));

    let stack = adw::ViewStack::new();
    let ov = overview_page(&node_count);
    let overview = ov.page.clone();
    let (remotes_widget, remotes_list) = remotes_page();
    let (syncs_widget, syncs_list, new_sync_btn) = syncs::page();
    let (mounts_widget, mounts_list) = mounts::page();
    let peers_pg = peers::page();
    let shared_pg = shared::page();
    let (backups_widget, backups_list, new_backup_btn) = backups::page();
    let (activity_widget, activity_speed, activity_list, activity_pause, activity_summary) =
        activity::page();
    stack.add_named(&overview, Some("overview"));
    stack.add_named(&remotes_widget, Some("remotes"));
    stack.add_named(&syncs_widget, Some("syncs"));
    stack.add_named(&mounts_widget, Some("mounts"));
    stack.add_named(&shared_pg.widget, Some("shared"));
    stack.add_named(&peers_pg.widget, Some("peers"));
    stack.add_named(&backups_widget, Some("backups"));
    stack.add_named(&activity_widget, Some("activity"));

    // Sidebar nav bound to the view stack.
    let nav_list = gtk::ListBox::new();
    nav_list.add_css_class("navigation-sidebar");
    nav_list.set_selection_mode(gtk::SelectionMode::Single);
    for page in PAGES {
        let row = gtk::ListBoxRow::new();
        row.add_css_class("nav");
        let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        hbox.set_margin_top(10);
        hbox.set_margin_bottom(10);
        hbox.set_margin_start(6);
        hbox.set_margin_end(6);
        hbox.append(&gtk::Image::from_icon_name(page.icon));
        hbox.append(&gtk::Label::new(Some(page.title)));
        row.set_child(Some(&hbox));
        nav_list.append(&row);
    }
    // Switch pages only on genuine activation (click / Enter), NOT on mere selection. GtkListBox
    // re-emits row-selected when it is unmapped/remapped (which happens every time the sidebar
    // collapses into an overlay), and driving the page off selection made those spurious events jump
    // to a different tab. Activation only fires from real user intent, so the page stays put.
    let stack_for_nav = stack.clone();
    nav_list.connect_row_activated(move |_, row| {
        if let Some(page) = PAGES.get(row.index() as usize) {
            stack_for_nav.set_visible_child_name(page.name);
        }
    });
    let start_idx = aid("ESP_PAGE")
        .and_then(|name| PAGES.iter().position(|p| p.name == name))
        .unwrap_or(0) as i32;
    nav_list.select_row(nav_list.row_at_index(start_idx).as_ref());
    if let Some(p) = PAGES.get(start_idx as usize) {
        stack.set_visible_child_name(p.name);
    }

    let brand_text = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let b1 = gtk::Label::new(Some("Oortery"));
    b1.add_css_class("title-4");
    b1.set_xalign(0.0);
    let b2 = gtk::Label::new(Some("mission control for your data"));
    b2.add_css_class("caption");
    b2.add_css_class("dim");
    b2.set_xalign(0.0);
    brand_text.append(&b1);
    brand_text.append(&b2);
    // The static evening-star glyph beside the name, so the brand carries the mark, not just text.
    let logo = gtk::Image::from_icon_name(APP_ID);
    logo.set_pixel_size(34);
    let brand = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    brand.append(&logo);
    brand.append(&brand_text);

    let sidebar_header = adw::HeaderBar::new();
    sidebar_header.set_title_widget(Some(&brand));
    sidebar_header.set_show_end_title_buttons(false);
    let sidebar_scroll = gtk::ScrolledWindow::new();
    sidebar_scroll.set_child(Some(&nav_list));
    sidebar_scroll.set_vexpand(true);
    let sidebar = adw::ToolbarView::new();
    sidebar.add_top_bar(&sidebar_header);
    sidebar.set_content(Some(&sidebar_scroll));
    // The maker, bottom-left under the menu: a plain link to Evening Star Productions.
    let maker = gtk::LinkButton::with_label(
        "https://productions.eveningstar.app",
        "Evening Star Productions",
    );
    maker.set_halign(gtk::Align::Center);
    maker.add_css_class("maker-link");
    let maker_bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    maker_bar.set_size_request(-1, 40);
    maker_bar.set_halign(gtk::Align::Fill);
    maker_bar.set_hexpand(true);
    maker.set_hexpand(true);
    maker_bar.append(&maker);
    sidebar.add_bottom_bar(&maker_bar);
    // Flat, so the footer shows the sidebar's own colour instead of libadwaita's raised bar colour.
    sidebar.set_bottom_bar_style(adw::ToolbarStyle::Flat);

    let content_header = adw::HeaderBar::new();
    // Sidebar toggle, shown only when the window is narrow enough that the sidebar collapses into an
    // overlay (see the breakpoint below). On a wide window it stays hidden and the sidebar is pinned.
    let sidebar_toggle = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-symbolic")
        .tooltip_text("Show the menu")
        .visible(false)
        .build();
    content_header.pack_start(&sidebar_toggle);
    let add_btn = icon_button("list-add-symbolic", "Add a remote");
    add_btn.add_css_class("suggested-action");
    content_header.pack_start(&add_btn);
    let title = adw::WindowTitle::new("Overview", "");
    content_header.set_title_widget(Some(&title));

    // Primary menu: the way to About (and the door into Evening Star).
    let menu_btn = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("Menu")
        .build();
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.set_margin_top(4);
    menu_box.set_margin_bottom(4);
    menu_box.set_margin_start(4);
    menu_box.set_margin_end(4);
    let settings_item = gtk::Button::with_label("Settings");
    settings_item.add_css_class("flat");
    settings_item.set_halign(gtk::Align::Fill);
    menu_box.append(&settings_item);
    let about_item = gtk::Button::with_label("About Oortery");
    about_item.add_css_class("flat");
    about_item.set_halign(gtk::Align::Fill);
    menu_box.append(&about_item);
    let diag_item = gtk::Button::with_label("Diagnostics");
    diag_item.add_css_class("flat");
    diag_item.set_halign(gtk::Align::Fill);
    menu_box.append(&diag_item);
    let quit_item = gtk::Button::with_label("Quit Oortery");
    quit_item.add_css_class("flat");
    quit_item.set_halign(gtk::Align::Fill);
    menu_box.append(&quit_item);
    let menu_pop = gtk::Popover::new();
    menu_pop.set_child(Some(&menu_box));
    menu_btn.set_popover(Some(&menu_pop));
    content_header.pack_end(&menu_btn);
    let title_for_notify = title.clone();
    let nav_for_notify = nav_list.clone();
    stack.connect_visible_child_notify(move |s| {
        if let Some(name) = s.visible_child_name() {
            if let Some((idx, p)) = PAGES.iter().enumerate().find(|(_, p)| p.name == name) {
                title_for_notify.set_title(p.title);
                // Keep the sidebar highlight on the page actually shown (resyncs any selection drift
                // from a sidebar collapse/expand).
                if let Some(row) = nav_for_notify.row_at_index(idx as i32) {
                    if !row.is_selected() {
                        nav_for_notify.select_row(Some(&row));
                    }
                }
            }
        }
    });
    if let Some(name) = stack.visible_child_name() {
        if let Some(p) = PAGES.iter().find(|p| p.name == name) {
            title.set_title(p.title);
        }
    }

    // Brief notices sit over the main area only (not the sidebar), so they center on it.
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&stack));
    let content = adw::ToolbarView::new();
    content.add_top_bar(&content_header);
    content.set_content(Some(&toasts));
    // The ISTL mark: the last line of the main window, centered (standing placement rule). It links to
    // the founding principles, so anyone can read what "In service to Life" means.
    let istl = gtk::LinkButton::with_label(
        "https://github.com/Evening-Star-System/orrery/blob/main/founding/FOUNDING.md",
        "ISTL",
    );
    istl.add_css_class("maker-link");
    istl.set_halign(gtk::Align::Center);
    istl.set_valign(gtk::Align::Center);
    istl.set_tooltip_text(Some("In service to Life: our founding principles"));
    istl.update_property(&[gtk::accessible::Property::Label(
        "In service to Life: our founding principles",
    )]);
    let istl_bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    istl_bar.set_size_request(-1, 40);
    istl_bar.set_halign(gtk::Align::Center);
    istl_bar.append(&istl);
    content.add_bottom_bar(&istl_bar);

    let split = adw::OverlaySplitView::new();
    split.set_sidebar(Some(&sidebar));
    split.set_content(Some(&content));
    split.set_max_sidebar_width(240.0);
    split.set_min_sidebar_width(210.0);
    // Toggle reflects and drives whether the collapsed sidebar overlay is showing.
    split
        .bind_property("show-sidebar", &sidebar_toggle, "active")
        .sync_create()
        .bidirectional()
        .build();
    // When the sidebar collapses or expands, GtkListBox can churn its selection; snap the highlight
    // back to the page the stack is actually showing so the active tab never drifts.
    let resync_nav = {
        let nav = nav_list.clone();
        let stack = stack.clone();
        move || {
            if let Some(name) = stack.visible_child_name() {
                if let Some(idx) = PAGES.iter().position(|p| p.name == name) {
                    if let Some(row) = nav.row_at_index(idx as i32) {
                        if !row.is_selected() {
                            nav.select_row(Some(&row));
                        }
                    }
                }
            }
        }
    };
    split.connect_collapsed_notify({
        let r = resync_nav.clone();
        move |_| r()
    });

    // Reopen at the size the user left it, but never larger than the screen. On a scaled / HiDPI
    // display the logical work area can be well under the saved size, which would push the window
    // bottom (and its buttons) off-screen. Clamp to the monitor geometry (logical px) so the whole
    // UI always fits; this only ever shrinks, never a regression on a big display.
    let ws = esp_core::load_window_state();
    let (mut win_w, mut win_h) = (ws.width, ws.height);
    if let Some(geo) = gdk::Display::default()
        .and_then(|d| d.monitors().item(0))
        .and_downcast::<gdk::Monitor>()
        .map(|m| m.geometry())
    {
        if geo.width() > 0 {
            win_w = win_w.min((geo.width() - 40).max(360));
        }
        if geo.height() > 0 {
            // Leave headroom for the top bar / desktop panels.
            win_h = win_h.min((geo.height() - 96).max(480));
        }
    }
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .default_width(win_w)
        .default_height(win_h)
        .width_request(360)
        .height_request(480)
        .content(&split)
        .build();
    if ws.maximized {
        window.maximize();
    }
    // Adaptive layout: below 1100px the sidebar collapses into a slide-over overlay (toggled by the
    // header button), so the content gets the full window width and its clamped form stops clipping on
    // a small or scaled/HiDPI window. Above 1100px the sidebar is pinned. This is the standard
    // libadwaita responsive pattern (what GNOME apps do when they get narrow).
    let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        1100.0,
        adw::LengthUnit::Px,
    ));
    breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
    breakpoint.add_setter(&sidebar_toggle, "visible", Some(&true.to_value()));
    window.add_breakpoint(breakpoint);
    // The close handler is connected once `Ui` exists (below), because it may need to ask about
    // unfinished uploads before quitting.

    let ui = Rc::new(Ui {
        window: window.clone(),
        toasts,
        split: split.clone(),
        providers,
        remotes_list,
        remotes_count: ov.remotes,
        node_count,
        syncs_list,
        mounts_list,
        backups_list,
        activity_list,
        activity_speed,
        activity_summary,
        active_label: ov.active,
        health_banner: ov.health_banner,
        health_icon: ov.health_icon,
        health_text: ov.health_text,
        health_sub: ov.health_sub,
        last_backup_label: ov.last_backup,
        coverage_label: ov.coverage,
        overview_onboarding: ov.onboarding,
        overview_tiles: ov.tiles,
        rcd: RefCell::new(None),
        syncthingd: RefCell::new(None),
        peers_list: peers_pg.list.clone(),
        peers_id: peers_pg.id_label.clone(),
        peers_qr: peers_pg.qr.clone(),
        peers_started: Cell::new(false),
        shared_list: shared_pg.list.clone(),
        shared: shared::SharedState::default(),
        active_syncs: Rc::new(Cell::new(0)),
        run_seq: Cell::new(0),
        live_watcher: RefCell::new(None),
        live_rx: RefCell::new(None),
        running_jobs: RefCell::new(std::collections::HashSet::new()),
        active_backups: Cell::new(0),
        shutting_down: Cell::new(false),
        quit_dialog_open: Cell::new(false),
        quit_waiting: Cell::new(false),
        watching: Cell::new(false),
        inhibit_cookie: Cell::new(None),
        cache_root: esp_core::cachedir::root_for_this_session(),
    });
    // The close button. Geometry is remembered first. In background mode, or while finishing uploads
    // before closing, it only hides; otherwise it asks to quit like the menu does (which checks for
    // unfinished uploads first). The real exit always goes through quit::finish.
    {
        let ui_w = Rc::downgrade(&ui);
        window.connect_close_request(move |w| {
            esp_core::save_window_state(&esp_core::WindowState {
                width: w.default_width(),
                height: w.default_height(),
                maximized: w.is_maximized(),
            });
            let Some(ui) = ui_w.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if esp_core::pref_bool(esp_core::KEEP_BACKGROUND) || ui.quit_waiting.get() {
                w.set_visible(false);
            } else {
                quit::request(&ui);
            }
            glib::Propagation::Stop
        });
    }
    if let Some(secs) = aid("ESP_QUIT_AFTER").and_then(|v| v.parse::<u32>().ok()) {
        let ui_q = ui.clone();
        glib::timeout_add_seconds_local_once(secs, move || quit::request(&ui_q));
    }
    // Reveal the app: show the real content and start reading data / scheduled work. Deferred
    // behind the lock screen when an app-lock password is set, so nothing runs while locked.
    let reveal: Rc<dyn Fn()> = {
        let (ui_r, window_r) = (ui.clone(), window.clone());
        Rc::new(move || {
            // Swap the lock screen out for the real content; without a lock it is already there.
            let shown = window_r.content();
            if shown.as_ref() != Some(ui_r.split.upcast_ref::<gtk::Widget>()) {
                window_r.set_content(Some(&ui_r.split));
            }
            refresh(&ui_r);
            syncs::refresh(&ui_r);
            mounts::refresh(&ui_r);
            backups::refresh(&ui_r);
            activity::start_polling(&ui_r);
            start_scheduler(&ui_r);
            // Live sync: one poll drains the watcher's channel for the app's lifetime, and the first
            // arm runs each Live job once to catch edits made while the app was closed.
            syncs::start_live_poll(&ui_r);
            syncs::rearm_live(&ui_r, true);
            // If the loads above set a damaged settings file aside, tell the user once rather than
            // letting their syncs/backups vanish silently.
            if esp_core::took_corrupt_recovery() {
                ui_r.toast(
                    "A settings file was unreadable and was set aside; some syncs or backups may need to be re-added.",
                );
            }
        })
    };
    if esp_core::lock_enabled() && aid("ESP_NO_LOCK").is_none() {
        let r = reveal.clone();
        let lock = lockscreen::build(Rc::new(move || r()));
        window.set_content(Some(&lock));
    } else {
        reveal();
    }

    {
        let (win, pop) = (window.clone(), menu_pop.clone());
        about_item.connect_clicked(move |_| {
            pop.popdown();
            about::present(&win);
        });
    }
    {
        let (ui_s, pop) = (ui.clone(), menu_pop.clone());
        settings_item.connect_clicked(move |_| {
            pop.popdown();
            prefs::present(&ui_s);
        });
    }
    {
        let (ui_d, pop) = (ui.clone(), menu_pop.clone());
        diag_item.connect_clicked(move |_| {
            pop.popdown();
            diagnostics::present(&ui_d);
        });
    }
    {
        // A real quit (even in background mode). quit::request checks for unfinished uploads first,
        // then stops the engine gracefully so mounts unmount and bookmarks are cleared.
        let (ui_q, pop) = (ui.clone(), menu_pop.clone());
        quit_item.connect_clicked(move |_| {
            pop.popdown();
            quit::request(&ui_q);
        });
    }

    let ui_for_add = ui.clone();
    add_btn.connect_clicked(move |_| add_remote::present(&ui_for_add));

    // Shared folders: list, New, and the background service when any exist.
    let ui_sh = ui.clone();
    shared_pg.new_btn.connect_clicked(move |_| {
        // Peers are listed in the dialog, so bring the engine up first.
        peers::refresh(&ui_sh);
        shared::new_dialog(&ui_sh);
    });
    shared::refresh(&ui);
    shared::start_service(&ui);

    // Peers: add a device, and start the engine + fill the page the first time it is opened.
    let ui_peers_add = ui.clone();
    peers_pg
        .add_btn
        .connect_clicked(move |_| peers::add_device_dialog(&ui_peers_add));
    let ui_peers_show = ui.clone();
    stack.connect_visible_child_notify(move |s| {
        if s.visible_child_name().is_some_and(|n| n == "peers") {
            peers::refresh(&ui_peers_show);
        }
    });
    // If Peers is the page shown at launch, the notify above was wired after that selection, so
    // trigger the first fill directly.
    if stack.visible_child_name().is_some_and(|n| n == "peers") {
        peers::refresh(&ui);
    }

    // Slow / restore all transfers from the Activity header (a global bandwidth throttle, honestly
    // labelled: it is not a true stop, which lives per-upload on the Syncs page).
    let ui_pause = ui.clone();
    activity_pause.connect_toggled(move |btn| {
        let slowed = btn.is_active();
        btn.set_label(if slowed { "Full speed" } else { "Slow all" });
        match ui_pause.ensure_rcd() {
            Ok(rcd) => {
                let rate = if slowed { "1" } else { "off" };
                if let Err(e) = esp_core::set_transfer_rate(rcd.port(), rate) {
                    ui_pause.toast(&format!("Could not change transfers: {e}"));
                } else {
                    ui_pause.toast(if slowed {
                        "Transfers slowed to a crawl"
                    } else {
                        "Transfers back to full speed"
                    });
                }
            }
            Err(e) => ui_pause.toast(&format!("Could not reach the engine: {e}")),
        }
    });

    let ui_for_new_sync = ui.clone();
    new_sync_btn.connect_clicked(move |_| syncs::present_new(&ui_for_new_sync, None));
    let ui_for_new_backup = ui.clone();
    new_backup_btn.connect_clicked(move |_| backups::present_new(&ui_for_new_backup, None));
    // Overview tiles open their page. Tiles are matched by position as inserted in overview_page: LAST BACKUP,
    // PROTECTED, REMOTES, RUNNING NOW. Setting the stack's page also moves the sidebar highlight (its
    // visible-child handler resyncs the row).
    ui.overview_tiles.set_activate_on_single_click(true);
    let stack_for_tiles = stack.clone();
    ui.overview_tiles.connect_child_activated(move |_, child| {
        let page = match child.index() {
            0 | 1 => "backups",
            2 => "remotes",
            _ => "activity",
        };
        stack_for_tiles.set_visible_child_name(page);
    });
    // First-run launcher buttons.
    let ui_connect = ui.clone();
    ov.connect_btn
        .connect_clicked(move |_| add_remote::present(&ui_connect));
    let ui_protect = ui.clone();
    ov.protect_btn
        .connect_clicked(move |_| backups::present_new(&ui_protect, None));

    // At a login-time background start (autostart passes --background) with background mode on, stay
    // hidden so nothing pops up; the mounts still restore and the window is one relaunch away.
    let start_hidden = START_BACKGROUND.load(std::sync::atomic::Ordering::Relaxed)
        && esp_core::pref_bool(esp_core::KEEP_BACKGROUND);
    if !start_hidden {
        window.present();
    }

    // Headless aid: log once a second how steadily the frame clock ticked (frames and the longest gap
    // between two frames), so a test can show the main loop never stalls while work runs behind it.
    if aid("ESP_FRAME_TRACE").is_some() {
        let (start, last, frames, worst) = (
            Cell::new(0i64),
            Cell::new(0i64),
            Cell::new(0u32),
            Cell::new(0i64),
        );
        window.add_tick_callback(move |_, clock| {
            let now = clock.frame_time();
            if start.get() == 0 {
                start.set(now);
                last.set(now);
            }
            worst.set(worst.get().max(now - last.get()));
            last.set(now);
            frames.set(frames.get() + 1);
            if now - start.get() >= 1_000_000 {
                esp_core::diag::info(format!(
                    "frames: {} in {} ms, longest gap {} ms",
                    frames.get(),
                    (now - start.get()) / 1000,
                    worst.get() / 1000
                ));
                start.set(now);
                frames.set(0);
                worst.set(0);
            }
            glib::ControlFlow::Continue
        });
    }

    // A tray icon so the app is reachable while it runs in the background (degrades to nothing
    // where there is no tray host, e.g. GNOME without the AppIndicator extension).
    tray::setup(&ui);

    // Repair settings an older Oortery wrote that have since gone bad (e.g. a retired Proton client
    // version), BEFORE anything connects, so no mount or sync races the old value. Local only (two
    // quick rclone config calls), independent of whether anything is remembered as mounted.
    for line in esp_core::heal_retired_settings() {
        esp_core::diag::info(line);
    }

    // Bring back whatever the user left mounted last time, so "stay mounted" survives restarts and
    // logins (paired with Start-at-login in Preferences). Quiet and best-effort; a no-op if nothing
    // was mounted.
    // This session in the upload ledger (what rclone has reported about waiting uploads), before
    // anything mounts. The cache root was read when `Ui` was built: a file read, decided by the last
    // clean quit, never here.
    let names: Vec<String> = esp_core::list_remotes()
        .map(|r| r.into_iter().map(|r| r.name).collect())
        .unwrap_or_default();
    if let Err(e) = esp_core::session::start(&names) {
        esp_core::diag::error(format!("Could not open the upload ledger: {e:#}"));
    }
    esp_core::diag::set_engine_lines(esp_core::session::engine_lines());

    mounts::auto_remount(&ui);
    mounts::start_background_checks(&ui);
    mounts::audit_actions(&ui);

    // Headless aid: auto-open the add-remote dialog for screenshots.
    if aid("ESP_DIALOG").is_some() {
        add_remote::present(&ui);
    }
    // Headless aid: auto-open the new-sync dialog for screenshots.
    if aid("ESP_SYNC_DIALOG").is_some() {
        syncs::present_new(&ui, None);
    }
    // Headless aid: auto-open the folder browser at ESP_BROWSE (a local subpath) for screenshots.
    if let Some(start) = aid("ESP_BROWSE") {
        folder_browser::present(&ui, "/".to_string(), start, std::rc::Rc::new(|_| {}));
    }
    // Headless aid: auto-open the About dialog for screenshots.
    if aid("ESP_ABOUT").is_some() {
        about::present(&window);
    }
    // Headless aid: auto-open the Settings dialog for screenshots.
    if aid("ESP_SETTINGS").is_some() {
        prefs::present(&ui);
    }
    // Headless aid: auto-open the new-backup dialog for screenshots.
    if aid("ESP_BACKUP_DIALOG").is_some() {
        backups::present_new(&ui, None);
    }
    // Headless aid: auto-open the edit dialog for the named remote.
    if let Some(name) = aid("ESP_EDIT") {
        add_remote::present_edit(&ui, &name);
    }
    // Headless aid: auto-open the Diagnostics dialog for screenshots.
    if aid("ESP_DIAG").is_some() {
        esp_core::diag::error("Example error for the screenshot: could not reach the backend");
        diagnostics::present(&ui);
    }
}

/// The widgets the Overview exposes for live updates (the health banner and the tiles).
struct OverviewWidgets {
    page: gtk::Widget,
    health_banner: gtk::Box,
    health_icon: gtk::Image,
    health_text: gtk::Label,
    health_sub: gtk::Label,
    last_backup: gtk::Label,
    coverage: gtk::Label,
    remotes: gtk::Label,
    active: gtk::Label,
    onboarding: gtk::Box,
    tiles: gtk::FlowBox,
    connect_btn: gtk::Button,
    protect_btn: gtk::Button,
}

fn overview_page(node_count: &Rc<Cell<usize>>) -> OverviewWidgets {
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(1000);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    // A vertical app never wants a horizontal scrollbar: content should fit or wrap, not scroll
    // sideways. This kills the stray bottom scrollbar on the dashboard.
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);

    let col = gtk::Box::new(gtk::Orientation::Vertical, 20);
    col.set_margin_top(24);
    col.set_margin_bottom(24);
    col.set_margin_start(24);
    col.set_margin_end(24);

    // The "are we OK?" banner: the first thing the eye lands on. Colour + icon + named verdict.
    let health_banner = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    health_banner.add_css_class("health-banner");
    let health_icon = gtk::Image::from_icon_name("emblem-ok-symbolic");
    health_icon.set_pixel_size(28);
    let health_texts = gtk::Box::new(gtk::Orientation::Vertical, 1);
    health_texts.set_hexpand(true);
    let health_text = gtk::Label::new(Some("Checking\u{2026}"));
    health_text.add_css_class("title-3");
    health_text.set_xalign(0.0);
    let health_sub = gtk::Label::new(None);
    health_sub.add_css_class("dim");
    health_sub.set_xalign(0.0);
    health_texts.append(&health_text);
    health_texts.append(&health_sub);
    health_banner.append(&health_icon);
    health_banner.append(&health_texts);
    health_banner.append(&help::button(&help::OVERVIEW));
    col.append(&health_banner);

    // The living-sky hero: brand and awe, now secondary to the verdict above it.
    let hero = gtk::DrawingArea::new();
    hero.add_css_class("hero");
    hero.set_content_height(300);
    hero.set_hexpand(true);
    let phase = Rc::new(Cell::new(0.0f64));
    hero.set_draw_func(glib::clone!(
        #[strong]
        node_count,
        #[strong]
        phase,
        move |_area, cr, w, h| {
            constellation::draw(cr, w as f64, h as f64, phase.get(), node_count.get());
        }
    ));
    // Cap the hero to ~30fps: the constellation is rasterised in software cairo every frame, so
    // repainting on every vsync is needless CPU that can make the whole UI feel choppy under load.
    let last_hero_draw = Cell::new(0i64);
    hero.add_tick_callback(move |area, clock| {
        // Honor the system "reduce motion" / disable-animations preference: hold a single static
        // frame instead of the continuous drift, for motion-sensitive and low-vision users.
        let animate = gtk::Settings::default()
            .map(|s| s.is_gtk_enable_animations())
            .unwrap_or(true);
        if !animate {
            return glib::ControlFlow::Continue;
        }
        let now = clock.frame_time();
        phase.set(now as f64 / 1_000_000.0);
        if now - last_hero_draw.get() >= 33_000 {
            last_hero_draw.set(now);
            area.queue_draw();
        }
        glib::ControlFlow::Continue
    });

    // Easter egg: press and hold the evening star (the sun, center of the hero) for 3 seconds to
    // open a place. Deliberately hidden: no cursor change, no hint. A press generation counter
    // means only an uninterrupted 3-second hold fires; a tap or a release cancels it.
    // TODO: replace EASTER_EGG_URL with the real destination.
    const EASTER_EGG_URL: &str = "https://eveningstar.app/"; // placeholder, replace later
    let egg = gtk::GestureClick::new();
    let egg_gen = Rc::new(Cell::new(0u64));
    let (gen_press, gen_release, gen_cancel) = (egg_gen.clone(), egg_gen.clone(), egg_gen.clone());
    let hero_hit = hero.clone();
    egg.connect_pressed(move |_g, _n, x, y| {
        let (w, h) = (hero_hit.width() as f64, hero_hit.height() as f64);
        let (cx, cy) = (w * 0.5, h * 0.52); // where constellation::draw puts the evening star
        if (x - cx).hypot(y - cy) <= w.min(h) * 0.16 {
            let g = gen_press.get().wrapping_add(1);
            gen_press.set(g);
            let gen_t = gen_press.clone();
            glib::timeout_add_seconds_local_once(3, move || {
                if gen_t.get() == g {
                    let _ = gtk::gio::AppInfo::launch_default_for_uri(
                        EASTER_EGG_URL,
                        None::<&gtk::gio::AppLaunchContext>,
                    );
                }
            });
        }
    });
    egg.connect_released(move |_, _, _, _| gen_release.set(gen_release.get().wrapping_add(1)));
    egg.connect_cancel(move |_, _| gen_cancel.set(gen_cancel.get().wrapping_add(1)));
    hero.add_controller(egg);

    col.append(&hero);

    // First-run: a welcoming two-step launcher instead of empty tiles. Shown only when nothing
    // is set up yet (toggled in update_overview).
    let onboarding = gtk::Box::new(gtk::Orientation::Vertical, 10);
    onboarding.add_css_class("stat-card");
    onboarding.set_visible(false);
    let ob_title = gtk::Label::new(Some("Welcome to the Oortery"));
    ob_title.add_css_class("title-3");
    ob_title.set_xalign(0.0);
    let ob_sub = gtk::Label::new(Some(
        "Protect your data in two steps: connect a place, then back up a folder.",
    ));
    ob_sub.add_css_class("dim");
    ob_sub.set_xalign(0.0);
    ob_sub.set_margin_bottom(6);
    let ob_steps = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    let connect_btn = gtk::Button::with_label("Connect a cloud");
    connect_btn.add_css_class("suggested-action");
    connect_btn.add_css_class("pill");
    let protect_btn = gtk::Button::with_label("Back up a folder");
    protect_btn.add_css_class("pill");
    ob_steps.append(&connect_btn);
    ob_steps.append(&protect_btn);
    onboarding.append(&ob_title);
    onboarding.append(&ob_sub);
    onboarding.append(&ob_steps);
    col.append(&onboarding);

    // Actionable tiles: freshness, coverage, remotes, and live activity. No vanity counters.
    // A FlowBox (not a fixed row) so the four tiles WRAP on a narrow/scaled window (4-across when
    // wide, 2x2 or 1-up when narrow) instead of forcing a wide minimum that made every page clip.
    let tiles = gtk::FlowBox::new();
    tiles.set_selection_mode(gtk::SelectionMode::None);
    tiles.set_homogeneous(true);
    // Cap at 2 per line so four tiles form a clean 2x2 (and 1-up only when very narrow), never the
    // ugly 3-on-top-1-left-aligned-below that max=4 produced when only three fit.
    tiles.set_min_children_per_line(1);
    tiles.set_max_children_per_line(2);
    tiles.set_column_spacing(16);
    tiles.set_row_spacing(16);
    let (last_card, last_backup) = stat_card("never", "LAST BACKUP", true);
    let (cov_card, coverage) = stat_card("0/0", "PROTECTED", false);
    let (rem_card, remotes) = stat_card("0", "REMOTES", false);
    let (act_card, active) = stat_card("0", "RUNNING NOW", false);
    // Each tile opens its page (wired in build_ui, by position).
    tiles.add_css_class("overview-tiles");
    for (card, tip) in [
        (&last_card, "Open Backups"),
        (&cov_card, "Open Backups"),
        (&rem_card, "Open Remotes"),
        (&act_card, "Open Activity"),
    ] {
        card.set_tooltip_text(Some(tip));
        card.set_cursor_from_name(Some("pointer"));
    }
    tiles.insert(&last_card, -1);
    tiles.insert(&cov_card, -1);
    tiles.insert(&rem_card, -1);
    tiles.insert(&act_card, -1);
    col.append(&tiles);

    scroll.set_child(Some(&col));
    clamp.set_child(Some(&scroll));
    OverviewWidgets {
        page: clamp.upcast(),
        health_banner,
        health_icon,
        health_text,
        health_sub,
        last_backup,
        coverage,
        remotes,
        active,
        onboarding,
        tiles,
        connect_btn,
        protect_btn,
    }
}

fn stat_card(number: &str, caption: &str, accent: bool) -> (gtk::Widget, gtk::Label) {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
    card.add_css_class("card");
    card.add_css_class("stat-card");
    let num = gtk::Label::new(Some(number));
    num.add_css_class("stat-number");
    if accent {
        num.add_css_class("stat-accent");
    }
    num.set_xalign(0.0);
    let cap = gtk::Label::new(Some(caption));
    cap.add_css_class("stat-caption");
    cap.set_xalign(0.0);
    card.append(&num);
    card.append(&cap);
    (card.upcast(), num)
}

fn remotes_page() -> (gtk::Widget, gtk::ListBox) {
    let clamp = adw::Clamp::new();
    clamp.set_maximum_size(820);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 10);
    col.set_margin_top(24);
    col.set_margin_bottom(24);
    col.set_margin_start(24);
    col.set_margin_end(24);

    let heading = gtk::Label::new(Some("Configured remotes"));
    heading.add_css_class("title-4");
    heading.set_xalign(0.0);
    let sub = gtk::Label::new(Some(
        "Every storage backend you have connected. rclone can reach many more.",
    ));
    sub.add_css_class("dim");
    sub.set_xalign(0.0);
    sub.set_margin_bottom(8);

    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);

    col.append(&help::heading(&heading, &help::REMOTES));
    col.append(&sub);
    col.append(&list);
    scroll.set_child(Some(&col));
    clamp.set_child(Some(&scroll));
    (clamp.upcast(), list)
}
