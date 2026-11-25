//! Desktop integration: make a mounted remote show up in the file manager's sidebar, the way a
//! plugged-in drive does. A FUSE mount is just a folder, so the desktop will not list it on its
//! own; we add a GTK "bookmark" for the mountpoint, which GNOME Files and most GTK file managers
//! read from `~/.config/gtk-3.0/bookmarks` (GTK4 apps read the same file). Added on mount, removed
//! on unmount, and pruned at startup/shutdown so a crash never leaves a dead entry pointing at an
//! empty folder.
//!
//! Linux-only. On other platforms every function is a no-op, so the cross-platform core stays
//! clean and the sidebar story gets its own native implementation later (Finder, Explorer).

/// Add a sidebar bookmark for a freshly mounted remote at `point`, labelled `label`.
pub fn add_place(point: &str, label: &str) {
    #[cfg(target_os = "linux")]
    if let Some(path) = linux::bookmarks_path() {
        linux::add_to(&path, point, label);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (point, label);
    }
}

/// Remove the sidebar bookmark for `point` (on unmount or when the remote is removed).
pub fn remove_place(point: &str) {
    #[cfg(target_os = "linux")]
    if let Some(path) = linux::bookmarks_path() {
        linux::remove_from(&path, point);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = point;
    }
}

/// Remove every bookmark we manage (any under `$HOME/Oortery/`). Run at startup and shutdown so a
/// prior crash cannot leave the sidebar pointing at mountpoints that are no longer live.
pub fn prune_places() {
    #[cfg(target_os = "linux")]
    if let (Some(path), Some(root)) = (linux::bookmarks_path(), linux::oortery_root()) {
        linux::prune_from(&path, &root);
    }
}

/// Install a menu launcher + icon into `~/.local/share` so the desktop can resolve this app's window
/// icon. A bare AppImage has no installed desktop entry, and a Wayland compositor shows a window's
/// icon by matching its app-id to an installed `.desktop` file, so without this the real icon never
/// appears and the user sees a generic placeholder. Writing the entry (filename == app-id) and
/// copying the bundled icon fixes the taskbar/overview icon and adds Oortery to the app menu.
///
/// AppImage-only and best-effort: it needs `$APPIMAGE` (the stable outer path) and `$APPDIR` (the
/// mounted bundle, where the icon lives), both set by the AppImage runtime. A dev/cargo run has
/// neither, so it is a no-op there. Idempotent: it just rewrites the same files.
pub fn install_launcher() {
    #[cfg(target_os = "linux")]
    linux::install_launcher();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};

    /// `~/.config/gtk-3.0/bookmarks`, honouring `$XDG_CONFIG_HOME`.
    pub(super) fn bookmarks_path() -> Option<PathBuf> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(config.join("gtk-3.0").join("bookmarks"))
    }

    /// The prefix that identifies a bookmark as ours: `file://` + `$HOME/Oortery/`.
    pub(super) fn oortery_root() -> Option<String> {
        let home = std::env::var("HOME").ok()?;
        Some(to_uri(&format!("{home}/Oortery/")))
    }

    /// Percent-encode a path into a `file://` URI, leaving the unreserved set and `/` intact (so a
    /// space becomes `%20` and the file manager parses the URI as a single field).
    pub(super) fn to_uri(path: &str) -> String {
        let mut s = String::from("file://");
        for &b in path.as_bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                    s.push(b as char);
                }
                _ => {
                    let _ = write!(s, "%{b:02X}");
                }
            }
        }
        s
    }

    /// The URI is the first whitespace-delimited field of a bookmark line (the rest is the label).
    fn uri_of(line: &str) -> Option<&str> {
        line.split_whitespace().next()
    }

    fn read_lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .map(|c| c.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// Write the bookmark file atomically (temp file + rename) so an interrupted write can never
    /// corrupt the user's existing bookmarks.
    fn write_lines(path: &Path, lines: &[String]) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("oortery-tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            for l in lines {
                writeln!(f, "{l}")?;
            }
        }
        std::fs::rename(&tmp, path)
    }

    pub(super) fn add_to(path: &Path, point: &str, label: &str) {
        let uri = to_uri(point);
        let mut lines = read_lines(path);
        if lines.iter().any(|l| uri_of(l) == Some(uri.as_str())) {
            return; // already present: idempotent
        }
        lines.push(format!("{uri} {label}"));
        let _ = write_lines(path, &lines);
    }

    pub(super) fn remove_from(path: &Path, point: &str) {
        let uri = to_uri(point);
        let lines = read_lines(path);
        if !lines.iter().any(|l| uri_of(l) == Some(uri.as_str())) {
            return; // nothing to do: avoid rewriting the file needlessly
        }
        let kept: Vec<String> = lines
            .into_iter()
            .filter(|l| uri_of(l) != Some(uri.as_str()))
            .collect();
        let _ = write_lines(path, &kept);
    }

    pub(super) fn prune_from(path: &Path, root_uri: &str) {
        let lines = read_lines(path);
        if !lines.iter().any(|l| matches_root(l, root_uri)) {
            return;
        }
        let kept: Vec<String> = lines
            .into_iter()
            .filter(|l| !matches_root(l, root_uri))
            .collect();
        let _ = write_lines(path, &kept);
    }

    fn matches_root(line: &str, root_uri: &str) -> bool {
        uri_of(line).is_some_and(|u| u.starts_with(root_uri))
    }

    const APP_ID: &str = "app.eveningstar.Oortery";

    /// `$XDG_DATA_HOME` or `~/.local/share`.
    fn data_home() -> Option<PathBuf> {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    }

    pub(super) fn install_launcher() {
        // Only meaningful from inside an AppImage: $APPIMAGE is the stable launcher path to run, and
        // $APPDIR is the mounted bundle holding the icon. A normal install / dev run has neither.
        let (Some(appimage), Some(appdir), Some(data)) = (
            std::env::var_os("APPIMAGE"),
            std::env::var_os("APPDIR"),
            data_home(),
        ) else {
            return;
        };
        let appimage = PathBuf::from(appimage);
        let appdir = PathBuf::from(appdir);

        // Copy the bundled scalable icon into the user icon theme so Icon=<app-id> resolves.
        let icon_src = appdir
            .join("usr/share/icons/hicolor/scalable/apps")
            .join(format!("{APP_ID}.svg"));
        let icon_dir = data.join("icons/hicolor/scalable/apps");
        if std::fs::create_dir_all(&icon_dir).is_ok() {
            let _ = std::fs::copy(&icon_src, icon_dir.join(format!("{APP_ID}.svg")));
        }

        // The menu entry. Filename MUST equal the app-id so a Wayland compositor maps the window
        // (whose app-id GTK sets from the application id) to this entry and reads its Icon.
        // StartupWMClass does the same for X11 window managers.
        let apps = data.join("applications");
        if std::fs::create_dir_all(&apps).is_ok() {
            let exec = appimage.to_string_lossy();
            let entry = format!(
                "[Desktop Entry]\n\
                 Type=Application\n\
                 Name=Oortery\n\
                 Comment=Mission control for all your data\n\
                 Exec={exec} %U\n\
                 Icon={APP_ID}\n\
                 Terminal=false\n\
                 Categories=Utility;Network;FileTransfer;\n\
                 StartupWMClass={APP_ID}\n"
            );
            let _ = std::fs::write(apps.join(format!("{APP_ID}.desktop")), entry);
        }

        // Nudge the icon cache if the tool is present (GTK also scans, so this is best-effort).
        let _ = std::process::Command::new("gtk-update-icon-cache")
            .arg("-f")
            .arg(data.join("icons/hicolor"))
            .output();
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        // A unique file per test (`name` must differ per caller) so parallel tests never share one.
        fn tmp(name: &str) -> PathBuf {
            let dir =
                std::env::temp_dir().join(format!("esp-bookmarks-{}-{}", std::process::id(), name));
            std::fs::create_dir_all(&dir).unwrap();
            dir.join("bookmarks")
        }

        #[test]
        fn uri_encodes_spaces_keeps_slashes() {
            assert_eq!(
                to_uri("/home/a/Oortery/My Drive"),
                "file:///home/a/Oortery/My%20Drive"
            );
        }

        #[test]
        fn add_is_idempotent_and_preserves_others() {
            let f = tmp("idempotent");
            std::fs::write(&f, "file:///home/a/Documents Documents\n").unwrap();
            add_to(&f, "/home/a/Oortery/Internxt", "Internxt");
            add_to(&f, "/home/a/Oortery/Internxt", "Internxt"); // twice: no duplicate
            let body = std::fs::read_to_string(&f).unwrap();
            assert_eq!(body.matches("Oortery/Internxt").count(), 1);
            assert!(body.contains("Documents Documents")); // user's bookmark untouched
            let _ = std::fs::remove_file(&f);
        }

        #[test]
        fn remove_only_our_line() {
            let f = tmp("remove");
            add_to(&f, "/home/a/Oortery/Internxt", "Internxt");
            std::fs::write(
                &f,
                format!("{}\nfile:///home/a/Pics Pics\n", {
                    let mut l = read_lines(&f);
                    l.pop().unwrap()
                }),
            )
            .unwrap();
            remove_from(&f, "/home/a/Oortery/Internxt");
            let body = std::fs::read_to_string(&f).unwrap();
            assert!(!body.contains("Oortery/Internxt"));
            assert!(body.contains("Pics Pics"));
            let _ = std::fs::remove_file(&f);
        }

        #[test]
        fn install_launcher_writes_entry_and_copies_icon() {
            let _env = crate::TEST_ENV_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let base = std::env::temp_dir().join(format!("esp-launcher-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let icon_src = base
                .join("appdir/usr/share/icons/hicolor/scalable/apps")
                .join("app.eveningstar.Oortery.svg");
            std::fs::create_dir_all(icon_src.parent().unwrap()).unwrap();
            std::fs::write(&icon_src, b"<svg/>").unwrap();
            let data = base.join("data");

            std::env::set_var("APPIMAGE", "/opt/Apps/Oortery-x86_64.AppImage");
            std::env::set_var("APPDIR", base.join("appdir"));
            std::env::set_var("XDG_DATA_HOME", &data);
            install_launcher();
            std::env::remove_var("APPIMAGE");
            std::env::remove_var("APPDIR");
            std::env::remove_var("XDG_DATA_HOME");

            let entry = data.join("applications/app.eveningstar.Oortery.desktop");
            let body = std::fs::read_to_string(&entry).expect("desktop entry written");
            assert!(
                body.contains("Exec=/opt/Apps/Oortery-x86_64.AppImage %U"),
                "{body}"
            );
            assert!(body.contains("Icon=app.eveningstar.Oortery"), "{body}");
            assert!(
                body.contains("StartupWMClass=app.eveningstar.Oortery"),
                "{body}"
            );
            // Filename equals the app-id so a Wayland compositor maps the window to it.
            assert!(entry.file_name().unwrap() == "app.eveningstar.Oortery.desktop");
            // Icon copied into the user theme where Icon=<app-id> resolves.
            assert!(data
                .join("icons/hicolor/scalable/apps/app.eveningstar.Oortery.svg")
                .exists());
            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn prune_removes_all_under_root_only() {
            let f = tmp("prune");
            add_to(&f, "/home/a/Oortery/Internxt", "Internxt");
            add_to(&f, "/home/a/Oortery/Backblaze", "Backblaze");
            std::fs::write(
                &f,
                format!(
                    "{}file:///home/a/Music Music\n",
                    std::fs::read_to_string(&f).unwrap()
                ),
            )
            .unwrap();
            prune_from(&f, &to_uri("/home/a/Oortery/"));
            let body = std::fs::read_to_string(&f).unwrap();
            assert!(!body.contains("Oortery/"));
            assert!(body.contains("Music Music"));
            let _ = std::fs::remove_file(&f);
        }
    }
}
