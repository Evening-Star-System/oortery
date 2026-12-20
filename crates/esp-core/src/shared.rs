//! Shared folders on Oortery's Syncthing engine (multi-device-sync S2): create a folder with the safe
//! join rule, version history, pause/resume around a cloud run, and the opt-in to reach devices away
//! from home. Everything goes through `syncthing cli` (folder JSON, `paused`, `type`, options) or the
//! documented REST endpoints in `st_rest` that the CLI lacks. Checked live against Syncthing 2.1.7.

use crate::p2p::StCtl;
use anyhow::{bail, Context, Result};
use std::path::Path;

/// Staggered versioning on every device that runs Oortery: versions of files RECEIVED from other
/// devices are kept up to 30 days (https://docs.syncthing.net/users/versioning.html). `maxSize`
/// exists only from Syncthing 2.2.0, so it is not set.
pub const VERSION_MAX_AGE_S: u64 = 2_592_000;
pub const VERSION_CLEANUP_S: u64 = 3_600;

/// Lines Oortery keeps in a shared folder's `.stignore` so rclone's own working files and Oortery's
/// own folder never travel between devices (rclone writes `<name>.<8hex>.partial` while
/// downloading, fs/operations/copy.go). `/.oortery` is anchored to the folder root (Syncthing
/// ignoring docs), so a person's own `sub/.oortery` still syncs.
pub const STIGNORE_LINES: &[&str] = &["*.partial", "/.oortery"];

/// How a folder joined: an empty folder publishes nothing, so it joins send-receive at once; a
/// non-empty one joins receive-only until the person has decided about its local files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Joined {
    SendReceive,
    ReceiveOnly,
}

/// Where a receive-only folder stands on its way to send-receive.
#[derive(Debug, Clone, PartialEq)]
pub enum JoinState {
    /// Switched to send-receive: nothing local differed and nothing was left to receive.
    Promoted,
    /// Still receiving from the other devices; check again later.
    Receiving { need_items: i64 },
    /// Files here differ from the shared folder; the person chooses per file (never an automatic revert).
    Choose { local_only: Vec<String> },
}

/// True when the directory has no entries at all (a missing directory counts as empty).
pub fn is_empty_dir(path: &Path) -> Result<bool> {
    match std::fs::read_dir(path) {
        Ok(mut it) => Ok(it.next().is_none()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The folder JSON `syncthing cli config folders add-json` takes.
pub fn folder_json(id: &str, label: &str, path: &str, joined: Joined) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "label": label,
        "path": path,
        "type": match joined { Joined::SendReceive => "sendreceive", Joined::ReceiveOnly => "receiveonly" },
        "versioning": {
            "type": "staggered",
            "params": { "maxAge": VERSION_MAX_AGE_S.to_string() },
            "cleanupIntervalS": VERSION_CLEANUP_S,
        },
    })
}

/// Make sure every Oortery line is in `.stignore`, keeping whatever the person already has there.
pub fn ensure_stignore(folder: &Path) -> Result<()> {
    let p = folder.join(".stignore");
    let existing = std::fs::read_to_string(&p).unwrap_or_default();
    let have: Vec<&str> = existing.lines().map(str::trim).collect();
    let missing: Vec<&str> = STIGNORE_LINES
        .iter()
        .copied()
        .filter(|l| !have.contains(l))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut out = existing.clone();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    for l in missing {
        out.push_str(l);
        out.push('\n');
    }
    std::fs::write(&p, out).with_context(|| format!("writing {}", p.display()))
}

/// Decide the next step for a receive-only folder from its documented status fields.
pub fn next_join_state(
    status: &crate::st_rest::FolderStatus,
    local_changed: impl FnOnce() -> Result<Vec<String>>,
) -> Result<JoinState> {
    if status.receive_only_total_items > 0 {
        return Ok(JoinState::Choose {
            local_only: local_changed()?,
        });
    }
    if status.need_total_items > 0 || status.state != "idle" {
        return Ok(JoinState::Receiving {
            need_items: status.need_total_items,
        });
    }
    Ok(JoinState::Promoted)
}

impl StCtl {
    /// Create (or re-create the config of) a Shared folder at `path` and return how it joined.
    pub fn create_shared_folder(&self, id: &str, label: &str, path: &Path) -> Result<Joined> {
        let joined = if is_empty_dir(path)? {
            Joined::SendReceive
        } else {
            Joined::ReceiveOnly
        };
        std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
        ensure_stignore(path)?;
        let p = path.to_str().context("folder path is not valid UTF-8")?;
        let json = folder_json(id, label, p, joined).to_string();
        self.cli(&["config", "folders", "add-json", &json])
            .context("adding the shared folder to syncthing")?;
        Ok(joined)
    }

    /// Share an existing folder with one more device.
    pub fn share_folder_with(&self, id: &str, device_id: &str) -> Result<()> {
        self.cli(&[
            "config",
            "folders",
            id,
            "devices",
            "add",
            "--device-id",
            device_id,
        ])?;
        Ok(())
    }

    /// Pause or resume a folder (`paused`): no index exchange while paused; a rescan on resume.
    pub fn set_folder_paused(&self, id: &str, paused: bool) -> Result<()> {
        self.cli(&[
            "config",
            "folders",
            id,
            "paused",
            "set",
            if paused { "true" } else { "false" },
        ])?;
        Ok(())
    }

    pub fn folder_paused(&self, id: &str) -> Result<bool> {
        Ok(self
            .cli(&["config", "folders", id, "paused", "get"])?
            .trim()
            == "true")
    }

    pub fn folder_type(&self, id: &str) -> Result<String> {
        Ok(self
            .cli(&["config", "folders", id, "type", "get"])?
            .trim()
            .to_string())
    }

    /// Check a receive-only folder and switch it to send-receive only when nothing local differs
    /// and nothing is left to receive. Never reverts local files.
    pub fn advance_join(&self, id: &str) -> Result<JoinState> {
        if self.folder_type(id)? == "sendreceive" {
            return Ok(JoinState::Promoted);
        }
        let rest = self.rest();
        let status = rest.folder_status(id)?;
        let state = next_join_state(&status, || rest.local_changed(id))?;
        if state == JoinState::Promoted {
            self.cli(&["config", "folders", id, "type", "set", "sendreceive"])?;
        }
        Ok(state)
    }

    /// The person decided about every local-only file ("Keep mine" for all that remain): publish
    /// them by switching to send-receive. Files they chose "Use the shared version" for must already
    /// have been moved aside with `set_aside_local`.
    pub fn accept_local_and_promote(&self, id: &str) -> Result<()> {
        self.cli(&["config", "folders", id, "type", "set", "sendreceive"])?;
        Ok(())
    }

    /// Opt-in reach: global discovery and relays let devices find each other away from home. Off
    /// by default (harden_config); turning it on is the person's disclosed choice.
    pub fn set_reach(&self, on: bool) -> Result<()> {
        let v = if on { "true" } else { "false" };
        self.cli(&["config", "options", "global-ann-enabled", "set", v])?;
        self.cli(&["config", "options", "relays-enabled", "set", v])?;
        Ok(())
    }
}

/// "Use the shared version" for one local file: move it into the folder's own hidden archive
/// (`<folder>/.oortery/archive/<stamp>/<rel>`, where bisync's backupDir1 also writes), never
/// deleted, so Syncthing pulls the shared copy in its place. `rel` must stay inside the folder.
pub fn set_aside_local(folder: &Path, rel: &str, stamp: &str) -> Result<std::path::PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("refusing a path outside the folder: {rel}");
    }
    if rel_path
        .components()
        .next()
        .is_some_and(|c| c.as_os_str() == crate::cloudlink::OORTERY_DIR)
    {
        bail!("refusing to set aside Oortery's own folder: {rel}");
    }
    let src = folder.join(rel_path);
    let dst = folder
        .join(crate::cloudlink::OORTERY_DIR)
        .join("archive")
        .join(stamp)
        .join(rel_path);
    if let Some(p) = dst.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::rename(&src, &dst).with_context(|| format!("moving {} aside", src.display()))?;
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::st_rest::FolderStatus;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("oortery-shared-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn folder_json_carries_type_and_thirty_day_staggered_versions() {
        let j = folder_json("v", "Vault", "/x", Joined::ReceiveOnly);
        assert_eq!(j["type"], "receiveonly");
        assert_eq!(j["versioning"]["type"], "staggered");
        assert_eq!(j["versioning"]["params"]["maxAge"], "2592000");
        assert_eq!(j["versioning"]["cleanupIntervalS"], 3600);
        assert!(j["versioning"]["params"].get("maxSize").is_none());
        assert_eq!(
            folder_json("v", "V", "/x", Joined::SendReceive)["type"],
            "sendreceive"
        );
    }

    #[test]
    fn stignore_is_completed_without_losing_the_persons_lines() {
        let d = tmp("ign");
        std::fs::write(d.join(".stignore"), "my-own-rule").unwrap();
        ensure_stignore(&d).unwrap();
        ensure_stignore(&d).unwrap(); // idempotent
        let s = std::fs::read_to_string(d.join(".stignore")).unwrap();
        assert!(s.starts_with("my-own-rule\n"));
        for l in STIGNORE_LINES {
            assert_eq!(s.lines().filter(|x| x == l).count(), 1, "{l} in {s}");
        }
    }

    #[test]
    fn join_waits_for_receiving_and_asks_about_local_files() {
        let mut s = FolderStatus {
            state: "idle".into(),
            ..Default::default()
        };
        assert_eq!(
            next_join_state(&s, || Ok(vec![])).unwrap(),
            JoinState::Promoted
        );
        s.need_total_items = 4;
        assert_eq!(
            next_join_state(&s, || Ok(vec![])).unwrap(),
            JoinState::Receiving { need_items: 4 }
        );
        s.need_total_items = 0;
        s.state = "syncing".into();
        assert!(matches!(
            next_join_state(&s, || Ok(vec![])).unwrap(),
            JoinState::Receiving { .. }
        ));
        s.receive_only_total_items = 2;
        assert_eq!(
            next_join_state(&s, || Ok(vec!["a".into(), "b".into()])).unwrap(),
            JoinState::Choose {
                local_only: vec!["a".into(), "b".into()]
            }
        );
    }

    #[test]
    fn set_aside_moves_into_the_archive_and_refuses_escapes() {
        let d = tmp("aside");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/f.c9r"), b"x").unwrap();
        let moved = set_aside_local(&d, "sub/f.c9r", "2026-12-19_120000").unwrap();
        assert!(!d.join("sub/f.c9r").exists());
        assert_eq!(std::fs::read(&moved).unwrap(), b"x");
        assert!(
            moved.starts_with(d.join(".oortery/archive/2026-12-19_120000")),
            "{moved:?}"
        );
        assert!(set_aside_local(&d, ".oortery/archive", "s").is_err());
        assert!(set_aside_local(&d, "../evil", "s").is_err());
        assert!(set_aside_local(&d, "/etc/passwd", "s").is_err());
    }

    #[test]
    fn empty_dir_detection() {
        let d = tmp("empty");
        assert!(is_empty_dir(&d).unwrap());
        assert!(is_empty_dir(&d.join("missing")).unwrap());
        std::fs::write(d.join("x"), b"").unwrap();
        assert!(!is_empty_dir(&d).unwrap());
    }
    /// Two real Syncthing 2.1.7 instances on loopback: an empty folder joins send-receive and
    /// receives; a non-empty folder joins receive-only and lists its local-only file for a choice.
    #[test]
    fn two_devices_share_a_folder_with_the_safe_join_rule() {
        if crate::p2p::syncthing_path().is_none() {
            eprintln!("syncthing not installed; skipping");
            return;
        }
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let root = tmp("two");
        let start = |name: &str| {
            std::env::set_var("XDG_CONFIG_HOME", root.join(name));
            let d = crate::p2p::Syncthingd::start().expect("start");
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            d.cli(&[
                "config",
                "options",
                "raw-listen-addresses",
                "add",
                &format!("tcp://127.0.0.1:{port}"),
            ])
            .unwrap();
            (d, port)
        };
        let (a, pa) = start("a");
        let (b, pb) = start("b");
        let (ida, idb) = (a.device_id().unwrap(), b.device_id().unwrap());
        a.add_peer(&idb, "B").unwrap();
        b.add_peer(&ida, "A").unwrap();
        a.cli(&[
            "config",
            "devices",
            &idb,
            "addresses",
            "add",
            &format!("tcp://127.0.0.1:{pb}"),
        ])
        .unwrap();
        b.cli(&[
            "config",
            "devices",
            &ida,
            "addresses",
            "add",
            &format!("tcp://127.0.0.1:{pa}"),
        ])
        .unwrap();

        // A: empty folder -> send-receive; then a file appears in it.
        let fa = root.join("fa");
        assert_eq!(
            a.ctl().create_shared_folder("vault", "Vault", &fa).unwrap(),
            Joined::SendReceive
        );
        std::fs::write(fa.join("doc.c9r"), b"from A").unwrap();
        a.ctl().share_folder_with("vault", &idb).unwrap();
        a.rest().scan("vault").unwrap();

        // B: non-empty folder (a stale local-only file) -> receive-only.
        let fb = root.join("fb");
        std::fs::create_dir_all(&fb).unwrap();
        std::fs::write(fb.join("stale.c9r"), b"old local").unwrap();
        assert_eq!(
            b.ctl().create_shared_folder("vault", "Vault", &fb).unwrap(),
            Joined::ReceiveOnly
        );
        b.ctl().share_folder_with("vault", &ida).unwrap();

        // B receives A's file and, because of its local-only file, asks instead of promoting.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        let state = loop {
            let _ = b.rest().scan("vault");
            let st = b.ctl().advance_join("vault");
            let got = std::fs::read(fb.join("doc.c9r")).ok();
            if let (Ok(JoinState::Choose { local_only }), Some(bytes)) = (&st, got) {
                if !local_only.is_empty() && bytes == b"from A" {
                    break st.unwrap();
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "never converged: {st:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(500));
        };
        assert_eq!(
            state,
            JoinState::Choose {
                local_only: vec!["stale.c9r".into()]
            }
        );
        assert_eq!(
            b.ctl().folder_type("vault").unwrap(),
            "receiveonly",
            "never promoted automatically"
        );
        assert_eq!(
            std::fs::read(fb.join("stale.c9r")).unwrap(),
            b"old local",
            "local file untouched"
        );

        // Pause and resume work and are reported.
        b.ctl().set_folder_paused("vault", true).unwrap();
        assert!(b.ctl().folder_paused("vault").unwrap());
        b.ctl().set_folder_paused("vault", false).unwrap();
        assert!(!b.ctl().folder_paused("vault").unwrap());

        // "Keep mine": promote; A then receives B's file.
        b.ctl().accept_local_and_promote("vault").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        while std::fs::read(fa.join("stale.c9r")).ok().as_deref() != Some(b"old local".as_slice()) {
            let _ = b.rest().scan("vault");
            assert!(
                std::time::Instant::now() < deadline,
                "A never received B's kept file"
            );
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        drop(a);
        drop(b);
        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&root);
    }
}
