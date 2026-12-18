//! Where rclone keeps Oortery's VFS cache (files waiting to upload live there), and when that changes.
//!
//! rclone's docs: "You should not run two copies of rclone using the same VFS cache with the same or
//! overlapping remotes ... This can potentially cause data corruption ... giving each rclone its own
//! cache hierarchy with --cache-dir". Oortery shares the person's rclone config, so it gets its own
//! cache root under XDG_DATA_HOME (data, not disposable cache). rclone also documents that unsent files
//! are uploaded "next time rclone is run with the same flags", and --cache-dir is one of those flags, so
//! the root only changes at a clean quit where rclone reported nothing waiting anywhere. Oortery never
//! moves, reads or deletes cache files.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Oortery's own cache root: `$XDG_DATA_HOME/oortery/rclone-cache`.
pub fn oortery_root() -> Option<PathBuf> {
    Some(crate::ledger::data_dir()?.join("rclone-cache"))
}

/// The recorded choice (so a later packaging move knows its source).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootState {
    pub root: PathBuf,
    pub switched_at: i64,
    /// The root rclone used before (as rc config/paths reported it).
    pub from: Option<PathBuf>,
}

fn state_path() -> Option<PathBuf> {
    Some(crate::ledger::data_dir()?.join("cache-root.json"))
}

/// The recorded root, if Oortery has switched. Only a file read: safe before anything starts.
pub fn recorded_root() -> Option<RootState> {
    let text = std::fs::read_to_string(state_path()?).ok()?;
    serde_json::from_str(&text).ok()
}

/// The cache dir to start the engine with: the recorded Oortery root, or None (rclone's own default,
/// the legacy root) until a clean quit has decided the switch.
pub fn root_for_this_session() -> Option<PathBuf> {
    recorded_root().map(|s| s.root)
}

/// Record the switch to the Oortery root.
pub fn record_switch(from: Option<PathBuf>, now: i64) -> Result<PathBuf> {
    let root = oortery_root().context("no home directory for the cache root")?;
    std::fs::create_dir_all(&root)?;
    let state = RootState {
        root: root.clone(),
        switched_at: now,
        from,
    };
    let path = state_path().context("no home directory for the cache root state")?;
    write_atomic(&path, &serde_json::to_vec_pretty(&state)?)?;
    Ok(root)
}

/// What a clean quit knows when it decides whether the next start may use the Oortery root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuitFacts {
    /// The engine answered every check (an unreachable engine is not a clean quit).
    pub engine_ok: bool,
    /// After unmounting everything and stopping every serve, rclone's vfs/list was empty.
    pub vfs_list_empty: bool,
    /// Writers were seen in any mount during the final check.
    pub writers_seen: bool,
    /// The ledger's blockers (Waiting, Unchecked, Orphaned, not excluded).
    pub blockers: usize,
    /// This session already runs on the Oortery root.
    pub already_switched: bool,
}

/// Whether to write the switch now. Pure, so it is tested exhaustively.
pub fn should_switch(f: &QuitFacts) -> bool {
    !f.already_switched && f.engine_ok && f.vfs_list_empty && !f.writers_seen && f.blockers == 0
}

/// Write `bytes` to `path` atomically: a 0600 temp file in the same dir (create_new), fsync, rename
/// over the target, fsync the dir.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().context("a file path has a parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut rnd = [0u8; 6];
    let _ = getrandom::getrandom(&mut rnd);
    let tag: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let tmp = dir.join(format!(
        ".{}.{tag}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    let written = f.write_all(bytes).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    std::fs::rename(&tmp, path).with_context(|| format!("placing {}", path.display()))?;
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Oortery's private folder for serve-check sockets: `$XDG_RUNTIME_DIR/oortery`, else
/// `$XDG_STATE_HOME/oortery/run`. Created 0700 and refused unless owned by us with no group or other
/// access. Leftover sockets of ours (from a crash) are removed: they are our files, not rclone's cache.
pub fn run_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(v) => PathBuf::from(v).join("oortery"),
        None => crate::rclonelog::log_dir()
            .context("no home directory for the run folder")?
            .parent()
            .context("log dir has a parent")?
            .join("run"),
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let m = std::fs::metadata(&dir)?;
        let uid = unsafe { libc::geteuid() };
        if m.uid() != uid || m.mode() & 0o077 != 0 {
            anyhow::bail!("{} is not private to this user", dir.display());
        }
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("s-") && n.ends_with(".sock") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    Ok(dir)
}

/// Unix socket paths are limited (108 bytes including the NUL on Linux); keep well under it.
pub const MAX_SOCKET_PATH: usize = 100;

/// A fresh socket path in `dir`, or None when it would be too long.
pub fn socket_path(dir: &Path) -> Option<PathBuf> {
    let mut rnd = [0u8; 6];
    let _ = getrandom::getrandom(&mut rnd);
    let tag: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    let p = dir.join(format!("s-{tag}.sock"));
    (p.as_os_str().len() < MAX_SOCKET_PATH).then_some(p)
}

/// Does this rclone command line hold a VFS (and so could share a cache with us)? `mount`,
/// `nfsmount`, `cmount`, `rcd` and `serve` do; `serve restic --stdio` (restic's backend) does not, nor
/// do clients such as `rclone rc` or `rclone config`.
pub fn holds_vfs(argv: &[String]) -> bool {
    let Some(bin) = argv.first() else {
        return false;
    };
    if Path::new(bin).file_name().and_then(|n| n.to_str()) != Some("rclone") {
        return false;
    }
    // Flag values ("--config FILE") look like words, so look for any holder command among the words.
    // A false match only postpones a check (the safe direction).
    let words: Vec<&str> = argv[1..]
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(String::as_str)
        .collect();
    if words
        .iter()
        .any(|w| matches!(*w, "mount" | "nfsmount" | "cmount" | "rcd"))
    {
        return true;
    }
    match words.iter().position(|w| *w == "serve") {
        Some(i) => !(words.get(i + 1) == Some(&"restic") && argv.iter().any(|a| a == "--stdio")),
        None => false,
    }
}

/// Other rclone processes of this user that hold a VFS, excluding `own_pid` (our rcd) and its
/// children. Their command lines, for a plain diagnostic.
#[cfg(target_os = "linux")]
pub fn other_vfs_holders(own_pid: Option<u32>) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::geteuid() };
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for p in procs.flatten() {
        let name = p.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if Some(pid) == own_pid || pid == std::process::id() {
            continue;
        }
        if p.metadata().map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let Ok(raw) = std::fs::read(p.path().join("cmdline")) else {
            continue;
        };
        let argv: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if !holds_vfs(&argv) {
            continue;
        }
        if let Some(own) = own_pid {
            let stat = std::fs::read_to_string(p.path().join("stat")).unwrap_or_default();
            // Field 4 (after the parenthesised name) is the parent pid.
            let ppid = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u32>().ok());
            if ppid == Some(own) {
                continue;
            }
        }
        found.push(argv.join(" "));
    }
    found
}

#[cfg(not(target_os = "linux"))]
pub fn other_vfs_holders(_own_pid: Option<u32>) -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn only_vfs_holding_rclone_commands_count() {
        assert!(holds_vfs(&s(&["/usr/bin/rclone", "mount", "x:", "/m"])));
        assert!(holds_vfs(&s(&["rclone", "--config", "c", "rcd"])));
        assert!(holds_vfs(&s(&["rclone", "serve", "webdav", "x:"])));
        assert!(holds_vfs(&s(&["rclone", "nfsmount", "x:", "/m"])));
        assert!(!holds_vfs(&s(&[
            "rclone", "serve", "restic", "--stdio", "x:"
        ])));
        assert!(!holds_vfs(&s(&["rclone", "rc", "vfs/queue"])));
        assert!(!holds_vfs(&s(&["rclone", "config", "dump"])));
        assert!(!holds_vfs(&s(&["rclone", "version"])));
        assert!(!holds_vfs(&s(&["/usr/bin/notrclone", "mount"])));
    }

    #[test]
    fn switch_only_when_every_fact_is_clean() {
        let clean = QuitFacts {
            engine_ok: true,
            vfs_list_empty: true,
            writers_seen: false,
            blockers: 0,
            already_switched: false,
        };
        assert!(should_switch(&clean));
        for bad in [
            QuitFacts {
                engine_ok: false,
                ..clean.clone()
            },
            QuitFacts {
                vfs_list_empty: false,
                ..clean.clone()
            },
            QuitFacts {
                writers_seen: true,
                ..clean.clone()
            },
            QuitFacts {
                blockers: 1,
                ..clean.clone()
            },
            QuitFacts {
                already_switched: true,
                ..clean.clone()
            },
        ] {
            assert!(!should_switch(&bad), "{bad:?}");
        }
    }

    #[test]
    fn atomic_write_is_private_and_replaces() {
        let dir = std::env::temp_dir().join(format!("esp-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("x.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "no temp left behind"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_dir_falls_back_is_private_and_cleans_our_sockets() {
        let _g = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::env::remove_var("XDG_RUNTIME_DIR");
        std::env::set_var("XDG_STATE_HOME", &base);
        let d = run_dir().unwrap();
        assert_eq!(d, base.join("oortery").join("run"));
        std::fs::write(d.join("s-old.sock"), b"").unwrap();
        std::fs::write(d.join("keep.txt"), b"").unwrap();
        let d2 = run_dir().unwrap();
        assert!(!d2.join("s-old.sock").exists());
        assert!(d2.join("keep.txt").exists());
        assert!(socket_path(&d2).is_some());
        assert!(socket_path(&base.join("x".repeat(120))).is_none());
        std::env::remove_var("XDG_STATE_HOME");
        let _ = std::fs::remove_dir_all(&base);
    }
}
