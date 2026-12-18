//! The Diagnostics dialog: this session's local log, shown so the user can read, copy, or save it to
//! send for support. Nothing is transmitted from here; saving writes a plain file the user shares by
//! hand. The log carries names and paths but never passwords, so it is safe to share for help.

use crate::Ui;
use adw::prelude::*;
use gtk::gio;
use std::rc::Rc;

pub fn present(ui: &Rc<Ui>) {
    let dialog = adw::Dialog::builder()
        .title("Diagnostics")
        .content_width(660)
        .content_height(560)
        .build();

    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let copy_btn = crate::icon_button("edit-copy-symbolic", "Copy all");
    let save_btn = gtk::Button::with_label("Save...");
    header.pack_start(&copy_btn);
    header.pack_end(&save_btn);
    toolbar.add_top_bar(&header);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    body.set_margin_start(12);
    body.set_margin_end(12);

    let note = gtk::Label::new(Some(
        "This log stays on your computer and is never sent automatically. It can contain file and \
         remote names and paths, but never passwords (rclone's own log is included with secrets removed). Copy or save it and share it only if you want help.",
    ));
    note.set_wrap(true);
    note.set_xalign(0.0);
    note.add_css_class("dim");
    body.append(&note);

    // Remotes Oortery has never used that still keep the upload cache from moving (they could not be
    // checked, e.g. an expired sign-in). The person may say they do not use them with Oortery; remotes
    // Oortery has used must be checked and get no such button.
    let ledger = esp_core::ledger::load();
    let mut unused: Vec<String> = ledger
        .entries
        .values()
        .filter(|e| !e.used && !e.excluded && e.state == esp_core::ledger::State::Unchecked)
        .map(|e| e.name.clone())
        .collect();
    unused.sort();
    unused.dedup();
    unused.retain(|n| !ledger.entries.values().any(|e| &e.name == n && e.used));
    if esp_core::cachedir::recorded_root().is_none() && !unused.is_empty() {
        let group = adw::PreferencesGroup::builder()
            .title("Remotes Oortery could not check")
            .description(
                "Oortery keeps rclone's upload cache where it is until every remote has been checked \
                 for unsent files. If you never use one of these with Oortery, say so here.",
            )
            .build();
        for name in unused {
            let row = adw::ActionRow::builder().title(name.as_str()).build();
            let btn = gtk::Button::with_label("Not Used with Oortery");
            btn.set_valign(gtk::Align::Center);
            let (ui_b, n) = (ui.clone(), name.clone());
            btn.connect_clicked(move |b| {
                let ok = esp_core::ledger::update(|l| l.exclude(&n).is_ok()).unwrap_or(false);
                if ok {
                    b.set_sensitive(false);
                    esp_core::diag::info(format!("{n} marked as not used with Oortery"));
                    esp_core::diag::set_engine_lines(esp_core::session::engine_lines());
                    ui_b.toast(&format!("{n} will not hold up the upload cache"));
                }
            });
            row.add_suffix(&btn);
            group.add(&row);
        }
        body.append(&group);
    }

    let text = esp_core::diag::export_full();
    let shown = text.clone();
    let view = gtk::TextView::new();
    view.set_editable(false);
    view.set_cursor_visible(false);
    view.set_monospace(true);
    view.set_wrap_mode(gtk::WrapMode::WordChar);
    view.buffer().set_text(&shown);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_vexpand(true);
    scroll.set_child(Some(&view));
    scroll.add_css_class("card");
    body.append(&scroll);

    toolbar.set_content(Some(&body));
    dialog.set_child(Some(&toolbar));

    {
        let (ui_c, text_c) = (ui.clone(), text.clone());
        copy_btn.connect_clicked(move |btn| {
            btn.clipboard().set_text(&text_c);
            ui_c.toast("Diagnostics copied to the clipboard");
        });
    }
    {
        let ui_s = ui.clone();
        let text_s = text.clone();
        save_btn.connect_clicked(move |_| {
            let chooser = gtk::FileDialog::builder()
                .title("Save diagnostics")
                .initial_name("oortery-diagnostics.txt")
                .build();
            if let Some(dir) = crate::default_save_dir() {
                chooser.set_initial_folder(Some(&gio::File::for_path(dir)));
            }
            let (ui_cb, text_cb) = (ui_s.clone(), text_s.clone());
            chooser.save(Some(&ui_s.window), gio::Cancellable::NONE, move |res| {
                let Ok(file) = res else { return };
                let Some(path) = file.path() else { return };
                match std::fs::write(&path, text_cb.as_bytes()) {
                    Ok(()) => ui_cb.toast(&format!("Saved to {}", path.display())),
                    Err(e) => ui_cb.error(&format!("Could not save diagnostics: {e}")),
                }
            });
        });
    }

    dialog.present(Some(&ui.window));
}
