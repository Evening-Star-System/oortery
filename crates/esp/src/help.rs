//! Page help: a small "i" button beside each page's heading that opens a short, plain-words
//! explanation of what the page is for and how to use it well (openspec change page-help). Every
//! text lives here, in one place, so it is easy to review against the code and to translate.

use gtk::prelude::*;

/// One page's help: a title and a few short paragraphs.
pub struct Help {
    pub title: &'static str,
    pub paras: &'static [&'static str],
}

pub const OVERVIEW: Help = Help {
    title: "Overview",
    paras: &[
        "A quick look at everything at once: whether all is well, the clouds and drives you have \
         connected, and what is moving right now.",
        "Green means nothing needs you. When something does need you, the top line says so and what \
         it is about.",
        "Use the menu on the left to go to each part of Oortery. Every page has one of these \
         \u{201c}i\u{201d} buttons if you want to know what it is for.",
    ],
};

pub const REMOTES: Help = Help {
    title: "Remotes",
    paras: &[
        "A remote is a place Oortery can keep your files: a cloud account (like Proton Drive or \
         Internxt), a server, or another drive. You connect each one once here, and every other page \
         can then use it.",
        "Your sign-in details are saved on this computer, in the same settings file the well-known \
         tool rclone uses, so they keep working with or without Oortery.",
        "Tip: give each remote a clear name, like \u{201c}Proton\u{201d} or \u{201c}Photos drive\u{201d}. \
         If a remote stops working because its sign-in expired, the circular-arrow button signs in \
         again.",
    ],
};

pub const SYNCS: Help = Help {
    title: "Syncs",
    paras: &[
        "A sync copies a folder from one place to another, and keeps doing it on a schedule you choose \
         (by hand, hourly, every 6 hours, daily, weekly, or Live: as soon as something changes).",
        "Copy adds new files and updates changed ones, and never deletes anything at the other end. \
         Mirror makes the other end match exactly, so a file you delete here is also removed there \
         (Oortery keeps what it removes in a dated archive folder).",
        "Best way to put a lot of files in the cloud, like a whole media library: keep them in a \
         folder on this computer, organised the way you want, and make a Copy sync from that folder \
         to the cloud. The cloud ends up organised exactly like your folder. From a folder on this \
         computer, Copy sends only new or changed files, and about once a day it checks the cloud and \
         re-sends anything missing (or use \u{201c}Re-check destination\u{201d}).",
        "Use Copy, not Mirror, if you might later delete files here to save space. If a big sync is \
         stopped partway, some files may be sent again next time; nothing is lost.",
    ],
};

pub const MOUNTS: Help = Help {
    title: "Mounts",
    paras: &[
        "A mount shows a cloud as a normal folder in your file manager. Nothing is downloaded until \
         you open a file, so it takes no space up front.",
        "Great for browsing, opening a file now and then, or saving a few files. Files you put in are \
         saved on this computer first and then uploaded in the background.",
        "For big batches (many gigabytes), keep in mind that every file waiting to upload stays on \
         this computer until it is sent, so you need that much free space. Let uploads finish before \
         you unmount or quit; Oortery tells you what is still uploading and anything unsent is \
         finished the next time Oortery starts.",
        "To upload a whole library and keep it organised, a Copy sync from a folder on this computer \
         is usually the better tool: see the Syncs page.",
    ],
};

pub const SHARED: Help = Help {
    title: "Shared folders",
    paras: &[
        "One folder kept the same on all your devices (computers and phone) and in step with the \
         clouds you choose. Change a file anywhere and the change reaches everywhere.",
        "One computer at a time keeps the clouds up to date; you can hand that job to another \
         computer with one click.",
        "Nothing is silently overwritten. If the same file changes in two places, both versions are \
         kept. Files that are replaced or deleted are kept for 30 days, and daily snapshots can keep \
         history for longer.",
        "Best for things you work on from more than one device, like a Cryptomator vault or your \
         documents. If files only need to get to the cloud, a Sync is simpler.",
    ],
};

pub const PEERS: Help = Help {
    title: "Peers",
    paras: &[
        "Connect your own devices straight to each other, with no cloud and no account in between. \
         Oortery uses Syncthing, a trusted open tool, to do it.",
        "To add your phone, install a Syncthing app on it and scan the code shown here. To add \
         another computer, share this computer\u{2019}s code with it. Only devices you approve can \
         connect.",
        "For now, devices find each other only when they are on the same home network (the same \
         Wi-Fi or wired network). Connecting while you are away from home is not available yet.",
        "Once devices are paired, share a folder between them on the Shared folders page.",
    ],
};

pub const BACKUPS: Help = Help {
    title: "Backups",
    paras: &[
        "A backup keeps snapshots: copies of your files as they were at a moment in time, so you can \
         go back if something is deleted, changed by mistake or damaged.",
        "A sync is not a backup: a sync copies a mistake to the other side too. A backup lets you go \
         back to before the mistake.",
        "Backups are locked (encrypted) on this computer before they leave, so the place you store \
         them cannot read them. Each new snapshot stores only what changed, so it stays small.",
        "Keep the recovery sheet Oortery saves for you somewhere safe. Without that key nobody, not \
         even us, can open the backup.",
    ],
};

pub const ACTIVITY: Help = Help {
    title: "Activity",
    paras: &[
        "What is moving right now: each file going to or coming from a cloud, with its progress, and \
         the speed between your own devices.",
        "Files saved into a mounted folder show here while they upload. When nothing is listed, \
         everything is caught up.",
        "Backups do not show here; see the Backups page for when each one last ran and how it went.",
    ],
};

/// The small "i" button that opens a page's help. Escape or a click outside closes it.
pub fn button(help: &'static Help) -> gtk::MenuButton {
    let col = gtk::Box::new(gtk::Orientation::Vertical, 10);
    col.set_margin_top(12);
    col.set_margin_bottom(12);
    col.set_margin_start(12);
    col.set_margin_end(12);
    let t = gtk::Label::new(Some(help.title));
    t.add_css_class("help-title");
    t.set_xalign(0.0);
    col.append(&t);
    for p in help.paras {
        let l = gtk::Label::new(Some(p));
        l.add_css_class("help-text");
        l.set_wrap(true);
        l.set_xalign(0.0);
        l.set_max_width_chars(46);
        l.set_width_chars(46);
        col.append(&l);
    }
    // Popovers stay small (GNOME HIG): the text scrolls inside a capped height.
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_height(true);
    scroll.set_max_content_height(300);
    scroll.set_child(Some(&col));
    let pop = gtk::Popover::new();
    pop.add_css_class("help-card");
    pop.set_child(Some(&scroll));
    let b = gtk::MenuButton::builder()
        .icon_name("help-about-symbolic")
        .tooltip_text("About this page")
        .valign(gtk::Align::Center)
        .build();
    b.add_css_class("flat");
    b.add_css_class("circular");
    b.update_property(&[gtk::accessible::Property::Label(&format!(
        "About the {} page",
        help.title
    ))]);
    b.set_popover(Some(&pop));
    b
}

/// A page heading with its help button right beside it.
/// Also gives every page title the same large title style.
pub fn heading(label: &gtk::Label, help: &'static Help) -> gtk::Box {
    label.remove_css_class("title-4");
    label.add_css_class("page-title");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.append(label);
    row.append(&button(help));
    row
}
