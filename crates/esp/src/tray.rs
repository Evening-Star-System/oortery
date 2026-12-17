//! A cross-desktop system-tray icon (StatusNotifierItem via ksni, pure Rust over D-Bus), so the
//! app is reachable while it runs in the background. Open re-shows the window; Quit really exits.
//! Two greyed lines at the top say what the app is doing (the same words as the Activity page).
//!
//! KDE Plasma, XFCE and most panels show this natively; GNOME needs the AppIndicator/
//! KStatusNotifierItem Shell extension. When there is no tray host, this degrades to nothing: the
//! window is still reachable by launching Oortery again, so we never strand the user.

use crate::Ui;
use adw::prelude::*;
use gtk::glib;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Where status text goes; set only when a tray host accepted the icon.
static STATUS: OnceLock<std::sync::Mutex<mpsc::Sender<(String, String)>>> = OnceLock::new();

/// The tray host re-reads the whole menu on every change, so changes are coalesced to one per this.
const MIN_GAP: Duration = Duration::from_secs(2);

/// What a tray menu click asks the UI thread to do.
enum TrayMsg {
    Open,
    Quit,
}

struct OorteryTray {
    tx: async_channel::Sender<TrayMsg>,
    headline: String,
    detail: String,
}

/// A dbusmenu label shows `_` as a mnemonic marker; double it so file and folder names read as typed.
fn menu_label(s: &str) -> String {
    s.replace('_', "__")
}

/// Tooltip descriptions may carry a subset of HTML; escape so names are shown, not parsed.
fn tooltip_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl ksni::Tray for OorteryTray {
    fn id(&self) -> String {
        crate::APP_ID.to_string()
    }
    fn title(&self) -> String {
        "Oortery".to_string()
    }
    fn icon_name(&self) -> String {
        crate::APP_ID.to_string()
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Oortery".into(),
            description: tooltip_text(&format!("{}\n{}", self.headline, self.detail)),
            ..Default::default()
        }
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        // Always the same five items, so item ids stay stable across updates and a click that
        // arrives just after a status change still lands on Open or Quit.
        vec![
            StandardItem {
                label: menu_label(&self.headline),
                enabled: false,
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: menu_label(&self.detail),
                enabled: false,
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Open Oortery".into(),
                activate: Box::new(|t: &mut Self| {
                    let _ = t.tx.send_blocking(TrayMsg::Open);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quit Oortery".into(),
                activate: Box::new(|t: &mut Self| {
                    let _ = t.tx.send_blocking(TrayMsg::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Install the tray icon and route its clicks onto the GTK main loop. Best-effort: if no tray host
/// is present the spawn fails and we simply carry on (the window stays reachable by relaunch).
pub fn setup(ui: &Rc<Ui>) {
    use ksni::blocking::TrayMethods;
    let (tx, rx) = async_channel::unbounded();
    let tray = OorteryTray {
        tx,
        headline: "Starting".into(),
        detail: "Checking your folders".into(),
    };
    let handle = match tray.spawn() {
        Ok(h) => h,
        Err(_) => return, // no StatusNotifier host (e.g. GNOME without the extension): degrade quietly
    };
    // The handle lives on its own thread: an update blocks on D-Bus, which must never stall the UI.
    let (stx, srx) = mpsc::channel::<(String, String)>();
    let _ = STATUS.set(std::sync::Mutex::new(stx));
    std::thread::spawn(move || {
        let mut shown: (String, String) = Default::default();
        let mut last = Instant::now() - MIN_GAP;
        while let Ok(mut next) = srx.recv() {
            // Coalesce: wait out the gap, keeping only the newest text.
            let wait = MIN_GAP.saturating_sub(last.elapsed());
            let deadline = Instant::now() + wait;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                match srx.recv_timeout(left) {
                    Ok(newer) => next = newer,
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            while let Ok(newer) = srx.try_recv() {
                next = newer;
            }
            if next != shown {
                let (h, d) = next.clone();
                if handle
                    .update(move |t| {
                        t.headline = h;
                        t.detail = d;
                    })
                    .is_none()
                {
                    return; // the tray service stopped
                }
                shown = next;
                last = Instant::now();
            }
        }
    });

    let ui = ui.clone();
    glib::spawn_future_local(async move {
        while let Ok(msg) = rx.recv().await {
            match msg {
                TrayMsg::Open => {
                    ui.window.set_visible(true);
                    ui.window.present();
                }
                TrayMsg::Quit => crate::quit::request(&ui),
            }
        }
    });
}

/// Show this status in the tray menu and tooltip. Cheap and non-blocking; does nothing when there is
/// no tray host. Repeats of the same text are dropped on the tray thread.
pub fn status(headline: &str, detail: &str) {
    if let Some(tx) = STATUS.get() {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send((headline.to_string(), detail.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ksni::Tray;

    #[test]
    fn the_menu_keeps_its_shape_and_shows_names_as_typed() {
        let (tx, _rx) = async_channel::unbounded();
        let t = OorteryTray {
            tx,
            headline: "Uploading 2 files to My_Stuff, 5%".into(),
            detail: "1 B of 2 B sent".into(),
        };
        let items = t.menu();
        assert_eq!(items.len(), 5);
        let std = |i: usize| match &items[i] {
            ksni::MenuItem::Standard(s) => (s.label.clone(), s.enabled),
            _ => panic!("item {i} is not a standard item"),
        };
        assert_eq!(std(0), ("Uploading 2 files to My__Stuff, 5%".into(), false));
        assert_eq!(std(1), ("1 B of 2 B sent".into(), false));
        assert!(matches!(items[2], ksni::MenuItem::Separator));
        assert_eq!(std(3), ("Open Oortery".into(), true));
        assert_eq!(std(4), ("Quit Oortery".into(), true));
        assert_eq!(tooltip_text("a<b>&c"), "a&lt;b&gt;&amp;c");
    }
}
