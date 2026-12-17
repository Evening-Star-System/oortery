//! The Activity page: a live look at what the engine is moving right now. It polls the shared
//! rcd daemon's `core/stats` and shows each in-flight transfer with its own progress bar,
//! updating rows in place so it flows instead of flickering.

use crate::{syncs, Ui};
use adw::prelude::*;
use esp_core::StallTracker;
use gtk::glib;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Build the Activity page. Returns the page, the total-throughput label, and the list.
pub fn page() -> (gtk::Widget, gtk::Label, gtk::ListBox, gtk::ToggleButton) {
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
    let heading = gtk::Label::new(Some("Activity"));
    heading.add_css_class("title-4");
    heading.set_xalign(0.0);
    let sub = gtk::Label::new(Some("What your data is doing right now."));
    sub.add_css_class("dim");
    sub.set_xalign(0.0);
    titles.append(&heading);
    titles.append(&sub);

    let speed = gtk::Label::new(None);
    speed.add_css_class("title-2");
    speed.add_css_class("stat-accent");
    speed.set_valign(gtk::Align::Center);

    // Slow/restore ALL transfers via a global bandwidth throttle. This is honestly a throttle, not a
    // stop (rclone's bwlimit cannot hit zero, and it does not touch directory listings), so it is
    // labelled as such; to truly stop one upload, use its Pause on the Syncs page. Wired in main.
    let pause = gtk::ToggleButton::with_label("Slow all");
    pause.set_valign(gtk::Align::Center);
    pause.set_tooltip_text(Some(
        "Slow every file transfer to a crawl to free up your connection. To fully stop one upload, \
         pause it on the Syncs page.",
    ));

    header.append(&titles);
    header.append(&speed);
    header.append(&pause);
    header.set_margin_bottom(6);

    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    list.set_selection_mode(gtk::SelectionMode::None);

    col.append(&header);
    col.append(&list);
    scroll.set_child(Some(&col));
    clamp.set_child(Some(&scroll));
    (clamp.upcast(), speed, list, pause)
}

/// One off-thread sample of what the engine is doing: the rclone transfer snapshot plus the
/// Syncthing byte total. Fetched on a worker so the UI thread never blocks on a subprocess.
struct Sample {
    act: esp_core::Activity,
    p2p_total: Option<i64>,
    /// What each mount still has to upload; refreshed every few seconds, not every tick.
    mounts: Option<Vec<esp_core::pending::MountCheck>>,
    /// Upload read-ahead per destination fs, for backends whose byte counter runs ahead of the network.
    windows: HashMap<String, Option<esp_core::tuning::UploadWindow>>,
}

/// Ticks between mount queue checks (600 ms each, so about every 5 s).
const MOUNT_CHECK_EVERY: u32 = 8;

/// The read-ahead window for a destination fs (`remote:` form), looked up once per remote.
fn window_for(port: u16, dst_fs: &str) -> Option<esp_core::tuning::UploadWindow> {
    if dst_fs.starts_with('/') || dst_fs.starts_with(':') {
        return None;
    }
    let remote = dst_fs.split(':').next().filter(|r| !r.is_empty())?;
    esp_core::tuning::upload_window_for_remote(port, remote)
}

/// The subtitle and bar fraction for a file being written back from a mount. `None` fraction means
/// pulse (a single-part upload on a buffered backend: there is no honest partial figure).
fn mount_upload_view(
    t: &esp_core::Transfer,
    name: &str,
    window: Option<esp_core::tuning::UploadWindow>,
) -> (String, Option<f64>) {
    let lead = format!("Saved to {name} folder, uploading");
    match window {
        Some(w) if w.applies(t.size) => {
            let sent = esp_core::tuning::confirmed_bytes(t.bytes, t.size, w.ahead());
            let frac = if t.size > 0 {
                sent as f64 / t.size as f64
            } else {
                0.0
            };
            (
                format!(
                    "{lead} \u{00b7} {} of {} sent (sending in parts)",
                    syncs::human_bytes(sent),
                    syncs::human_bytes(t.size)
                ),
                Some(frac),
            )
        }
        Some(_) => (format!("{lead} \u{00b7} sending"), None),
        None => (
            format!("{lead} \u{00b7} {}", transfer_sub(t)),
            Some((t.percentage / 100.0).clamp(0.0, 1.0)),
        ),
    }
}

/// The mount a write-back transfer belongs to: matched by the fs string rclone reports for both.
fn mount_name_for(t: &esp_core::Transfer, mounts: &[esp_core::pending::MountCheck]) -> String {
    for m in mounts {
        if let esp_core::pending::MountCheck::Known(s) = m {
            if s.fs == t.dst_fs {
                return s.name.clone();
            }
        }
    }
    t.dst_fs
        .split(':')
        .next()
        .filter(|r| !r.is_empty() && !t.dst_fs.starts_with('/'))
        .unwrap_or("cloud")
        .to_string()
}

/// Start the live poll. Runs for the app's lifetime; only touches the daemon when it exists.
///
/// The main thread must never shell out to the engine: under load (a dozen large transfers, or a big
/// WebDAV directory opened in the file manager) a blocking `rclone rc` / `syncthing cli` call stalls
/// for seconds and freezes the whole UI. So a 600ms timer only triggers; a worker thread fetches a
/// `Sample` and hands it back over a channel; the consumer renders. A single-in-flight guard means a
/// slow daemon just delays the next sample instead of piling up threads or blocking the loop.
pub fn start_polling(ui: &Rc<Ui>) {
    let (tx, rx) = async_channel::unbounded::<Sample>();
    // True while a fetch is outstanding, so we never launch a second before the first returns.
    let in_flight = Rc::new(Cell::new(false));
    let tick = Rc::new(Cell::new(0u32));
    let windows: std::sync::Arc<
        std::sync::Mutex<HashMap<String, Option<esp_core::tuning::UploadWindow>>>,
    > = Default::default();

    // Trigger (main thread, non-blocking): snapshot the connection params and spawn the fetch.
    {
        let ui = ui.clone();
        let in_flight = in_flight.clone();
        let tx = tx.clone();
        let (tick, windows) = (tick.clone(), windows.clone());
        glib::timeout_add_local(Duration::from_millis(600), move || {
            if in_flight.get() {
                return glib::ControlFlow::Continue; // previous fetch still running; skip this tick
            }
            let port = ui.rcd.borrow().as_ref().map(|r| r.port());
            // Snapshot plain, Send params for the Syncthing sample; the daemon handle never crosses.
            let p2p = ui.syncthingd.borrow().as_ref().map(|d| d.sample_params());
            match port {
                Some(port) => {
                    in_flight.set(true);
                    let tx = tx.clone();
                    let n = tick.get();
                    tick.set(n.wrapping_add(1));
                    let check = n % MOUNT_CHECK_EVERY == 0;
                    let windows = windows.clone();
                    std::thread::spawn(move || {
                        let act = esp_core::activity(port);
                        let p2p_total = p2p.and_then(|(pt, key, home)| {
                            esp_core::p2p::transfer_bytes_total_at(pt, &key, &home).ok()
                        });
                        let mounts = if check {
                            esp_core::pending::check_mounts(port).ok()
                        } else {
                            None
                        };
                        let mut known = windows.lock().map(|w| w.clone()).unwrap_or_default();
                        for t in act.transfers.iter().filter(|t| t.is_mount_upload()) {
                            if !known.contains_key(&t.dst_fs) {
                                let w = window_for(port, &t.dst_fs);
                                known.insert(t.dst_fs.clone(), w);
                                if let Ok(mut shared) = windows.lock() {
                                    shared.insert(t.dst_fs.clone(), w);
                                }
                            }
                        }
                        let _ = tx.send_blocking(Sample {
                            act,
                            p2p_total,
                            mounts,
                            windows: known,
                        });
                    });
                }
                None => {
                    // No daemon: render idle without any subprocess call.
                    let _ = tx.send_blocking(Sample {
                        act: esp_core::Activity::default(),
                        p2p_total: None,
                        mounts: Some(Vec::new()),
                        windows: HashMap::new(),
                    });
                }
            }
            glib::ControlFlow::Continue
        });
    }

    // Consumer (main thread): render each sample as it arrives.
    let rows: Rc<RefCell<HashMap<String, (adw::ActionRow, gtk::ProgressBar)>>> =
        Rc::new(RefCell::new(HashMap::new()));
    let placeholder: Rc<RefCell<Option<adw::ActionRow>>> = Rc::new(RefCell::new(None));
    // Detect transfers frozen at 0 B/s so a silent hang is visible, not mistaken for slow.
    let stalls = Rc::new(RefCell::new(StallTracker::new(
        esp_core::DEFAULT_STALL_SECS,
    )));
    let started = Instant::now();
    // The latest mount queue check, kept between the (less frequent) refreshes.
    let mounts: Rc<RefCell<Vec<esp_core::pending::MountCheck>>> = Rc::new(RefCell::new(Vec::new()));
    // Last P2P sample (cumulative bytes, time) so we can derive a live device-to-device rate.
    let p2p_last: Rc<Cell<(i64, f64)>> = Rc::new(Cell::new((0, 0.0)));
    let ui = ui.clone();

    glib::spawn_future_local(async move {
        while let Ok(sample) = rx.recv().await {
            in_flight.set(false);
            if let Some(m) = sample.mounts.clone() {
                // Anything still to upload: watch it (holds off logout until it drains).
                if m.iter().any(|c| !c.is_idle()) {
                    crate::quit::watch(&ui);
                }
                *mounts.borrow_mut() = m;
            }
            let mounts_now = mounts.borrow().clone();
            let act = &sample.act;
            let stalled = stalls
                .borrow_mut()
                .observe(started.elapsed().as_secs_f64(), &act.transfers);

            let speed_text = if act.speed > 1.0 {
                format!("{}/s", syncs::human_bytes(act.speed as i64))
            } else {
                String::new()
            };
            ui.activity_speed.set_text(&speed_text);

            let mut map = rows.borrow_mut();
            let mut seen = HashSet::new();
            for t in &act.transfers {
                seen.insert(t.name.clone());
                let is_stalled = stalled.contains(&t.name);
                let (base, frac) = if t.is_mount_upload() {
                    let w = sample.windows.get(&t.dst_fs).copied().flatten();
                    mount_upload_view(t, &mount_name_for(t, &mounts_now), w)
                } else {
                    (
                        transfer_sub(t),
                        Some((t.percentage / 100.0).clamp(0.0, 1.0)),
                    )
                };
                let subtitle = if is_stalled {
                    format!("Stalled \u{00b7} no progress \u{00b7} {base}")
                } else {
                    base
                };
                let set_bar = |bar: &gtk::ProgressBar| match frac {
                    Some(f) => bar.set_fraction(f),
                    None => bar.pulse(),
                };
                if let Some((row, bar)) = map.get(&t.name) {
                    set_bar(bar);
                    row.set_subtitle(&subtitle);
                    mark_stalled(row, is_stalled);
                } else {
                    let row = adw::ActionRow::builder()
                        .title(&t.name)
                        .subtitle(&subtitle)
                        .build();
                    // Directionally-correct icon: up for uploads, down for downloads, both ways for
                    // a sideways (remote-to-remote) move. Set once; a file's direction never changes.
                    let dir_icon = match t.direction() {
                        esp_core::Direction::Upload => "network-transmit-symbolic",
                        esp_core::Direction::Download => "network-receive-symbolic",
                        esp_core::Direction::Sideways => "network-transmit-receive-symbolic",
                    };
                    row.add_prefix(&gtk::Image::from_icon_name(dir_icon));
                    let bar = gtk::ProgressBar::new();
                    bar.set_valign(gtk::Align::Center);
                    bar.set_width_request(160);
                    set_bar(&bar);
                    row.add_suffix(&bar);
                    ui.activity_list.append(&row);
                    mark_stalled(&row, is_stalled);
                    map.insert(t.name.clone(), (row, bar));
                }
            }
            // Files saved into a mount that are queued but not moving yet: one row per mount, from the
            // same check the quit dialog uses, so the page and the dialog never disagree.
            for m in &mounts_now {
                let esp_core::pending::MountCheck::Known(st) = m else {
                    continue;
                };
                let moving = act
                    .transfers
                    .iter()
                    .filter(|t| t.is_mount_upload() && t.dst_fs == st.fs)
                    .count();
                let waiting = st.queued.len().saturating_sub(moving);
                if waiting == 0 {
                    continue;
                }
                let key = format!("\u{0}waiting:{}", st.mount_point);
                seen.insert(key.clone());
                let (title, sub) = waiting_text(waiting, &st.name, st.retrying(), st.bytes());
                if let Some((row, _)) = map.get(&key) {
                    row.set_title(&title);
                    row.set_subtitle(&sub);
                } else {
                    let row = adw::ActionRow::builder()
                        .title(&title)
                        .subtitle(&sub)
                        .build();
                    row.add_prefix(&gtk::Image::from_icon_name("network-transmit-symbolic"));
                    let bar = gtk::ProgressBar::new();
                    bar.set_visible(false);
                    row.add_suffix(&bar);
                    ui.activity_list.append(&row);
                    map.insert(key, (row, bar));
                }
            }
            // Device-to-device (Syncthing) throughput, shown alongside cloud transfers. We have no
            // per-folder percentage from the CLI, so this is a live rate from the connection totals; a
            // pulsing bar conveys motion. The row appears only while data is actually flowing.
            let p2p_key = "\u{0}peer-sync".to_string(); // reserved key; a real filename cannot contain NUL
            let now_t = started.elapsed().as_secs_f64();
            let mut p2p_rate = 0i64;
            // The total was sampled off-thread (sample.p2p_total); derive a live rate from the delta.
            if let Some(total) = sample.p2p_total {
                let (last_total, last_t) = p2p_last.get();
                let dt = now_t - last_t;
                if last_t > 0.0 && dt > 0.0 && total >= last_total {
                    p2p_rate = ((total - last_total) as f64 / dt) as i64;
                }
                p2p_last.set((total, now_t));
            }
            if p2p_rate > 1024 {
                seen.insert(p2p_key.clone());
                let sub = format!(
                    "Device-to-device \u{00b7} {}/s",
                    syncs::human_bytes(p2p_rate)
                );
                if let Some((row, bar)) = map.get(&p2p_key) {
                    row.set_subtitle(&sub);
                    bar.pulse();
                } else {
                    let row = adw::ActionRow::builder()
                        .title("Peer sync")
                        .subtitle(&sub)
                        .build();
                    row.add_prefix(&gtk::Image::from_icon_name("network-wireless-symbolic"));
                    let bar = gtk::ProgressBar::new();
                    bar.set_valign(gtk::Align::Center);
                    bar.set_width_request(160);
                    bar.pulse();
                    row.add_suffix(&bar);
                    ui.activity_list.append(&row);
                    map.insert(p2p_key.clone(), (row, bar));
                }
            }

            // Drop rows for transfers that finished.
            let gone: Vec<String> = map.keys().filter(|k| !seen.contains(*k)).cloned().collect();
            for k in gone {
                if let Some((row, _)) = map.remove(&k) {
                    ui.activity_list.remove(&row);
                }
            }

            // Idle placeholder when nothing is moving.
            let empty = map.is_empty();
            drop(map);
            let mut ph = placeholder.borrow_mut();
            if empty && ph.is_none() {
                let row = adw::ActionRow::builder()
                    .title("Nothing moving right now")
                    .subtitle("Run a sync and watch it flow here.")
                    .build();
                row.add_prefix(&gtk::Image::from_icon_name("weather-clear-night-symbolic"));
                ui.activity_list.append(&row);
                *ph = Some(row);
            } else if !empty {
                if let Some(row) = ph.take() {
                    ui.activity_list.remove(&row);
                }
            }
        }
    });
}

/// Toggle the warning styling on a row whose transfer is stalled, so a frozen transfer reads
/// as a problem at a glance rather than just slow.
fn mark_stalled(row: &adw::ActionRow, stalled: bool) {
    if stalled {
        row.add_css_class("warning");
    } else {
        row.remove_css_class("warning");
    }
}

/// Title and subtitle of a mount's "waiting" row.
fn waiting_text(waiting: usize, name: &str, retrying: usize, bytes: i64) -> (String, String) {
    let mut title = format!(
        "{waiting} more {} waiting to upload to {name}",
        if waiting == 1 { "file" } else { "files" }
    );
    if retrying > 0 {
        title.push_str(" (retrying)");
    }
    let sub = format!(
        "Saved in your {name} folder \u{00b7} {} queued in total",
        syncs::human_bytes(bytes)
    );
    (title, sub)
}

fn transfer_sub(t: &esp_core::Transfer) -> String {
    let moved = syncs::human_bytes(t.bytes);
    let total = syncs::human_bytes(t.size);
    let rate = format!("{}/s", syncs::human_bytes(t.speed.max(0.0) as i64));
    match t.eta {
        Some(e) if e > 0.0 => format!(
            "{moved} of {total} \u{00b7} {rate} \u{00b7} ETA {}",
            syncs::human_secs(e)
        ),
        _ => format!("{moved} of {total} \u{00b7} {rate}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wb(bytes: i64, size: i64) -> esp_core::Transfer {
        esp_core::Transfer {
            name: "Movies/a.mkv".into(),
            bytes,
            size,
            src_fs: ":local{x}:/c/vfs/Internxt".into(),
            dst_fs: "Internxt:".into(),
            ..Default::default()
        }
    }

    #[test]
    fn internxt_mount_upload_shows_bytes_really_sent() {
        let w = esp_core::tuning::upload_window("internxt", &Default::default());
        let size = 4_000_000_000;
        let (sub, frac) = mount_upload_view(&wb(125_829_120, size), "Internxt", w);
        assert_eq!(
            sub,
            format!(
                "Saved to Internxt folder, uploading \u{00b7} {} of {} sent (sending in parts)",
                syncs::human_bytes(0),
                syncs::human_bytes(size)
            )
        );
        assert_eq!(frac, Some(0.0));
        // A small file goes up in one part: no honest partial figure, so the bar pulses.
        let (sub, frac) = mount_upload_view(&wb(1_000_000, 50_000_000), "Internxt", w);
        assert!(sub.ends_with("sending"), "{sub}");
        assert_eq!(frac, None);
    }

    #[test]
    fn waiting_row_text() {
        let (t, _) = waiting_text(7, "Internxt", 0, 1);
        assert_eq!(t, "7 more files waiting to upload to Internxt");
        let (t, _) = waiting_text(1, "Internxt", 1, 1);
        assert_eq!(t, "1 more file waiting to upload to Internxt (retrying)");
    }
}
