//! Checking for unsent uploads WITHOUT a mount, the rclone way (rc serve/start + vfs/queue + vfs/stats).
//! A file that a killed daemon left waiting in rclone's cache must be reported by a serve-check on a
//! fresh daemon, finished by rclone, and land intact; a remote that cannot be opened must read Unknown,
//! never Clear. Needs rclone 1.76.0 or newer on PATH (run with the bundled binary first on PATH); skips
//! otherwise. No FUSE needed.

use esp_core::engine::{rc_at_timeout, Rcd};
use esp_core::pending::{ask_vfs, list_serves, serve_check, stop_serve, Pending};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn new_enough() -> bool {
    esp_core::rclonelog::installed_version().is_some_and(|v| v >= (1, 76, 0))
}

/// What exists under the person's real Oortery and rclone folders (path and modification time), so
/// the test can prove it left them alone.
fn snapshot(home: &Path) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
    fn walk(p: &Path, out: &mut Vec<(PathBuf, Option<std::time::SystemTime>)>) {
        let meta = std::fs::symlink_metadata(p).ok();
        out.push((
            p.to_path_buf(),
            meta.as_ref().and_then(|m| m.modified().ok()),
        ));
        if meta.is_some_and(|m| m.is_dir()) {
            if let Ok(rd) = std::fs::read_dir(p) {
                let mut kids: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                kids.sort();
                for k in kids {
                    walk(&k, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    for rel in [
        ".local/share/oortery/rclone-cache",
        ".local/share/oortery/cache-root.json",
        ".local/share/oortery/uploads.json",
        ".local/state/oortery/logs",
    ] {
        walk(&home.join(rel), &mut out);
    }
    out
}

fn sha256(p: &Path) -> String {
    let out = Command::new("sha256sum")
        .arg(p)
        .output()
        .expect("sha256sum");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string()
}

/// Put one file into rclone's cache for `fs` with a one-hour write-back, so it stays waiting, using
/// rclone's own webdav server on a unix socket and curl as the client.
fn leave_waiting(port: u16, fs: &str, sock: &Path, src: &Path, name: &str) {
    let started = rc_at_timeout(
        port,
        "serve/start",
        serde_json::json!({
            "type": "webdav",
            "fs": fs,
            "addr": format!("unix://{}", sock.display()),
            "vfsOpt": { "CacheMode": "full", "WriteBack": "1h" },
        }),
        Duration::from_secs(20),
    )
    .expect("webdav serve starts");
    assert!(started.get("id").is_some());
    let code = Command::new("curl")
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "--unix-socket",
        ])
        .arg(sock)
        .arg("-T")
        .arg(src)
        .arg(format!("http://localhost/{name}"))
        .output()
        .expect("curl");
    assert_eq!(String::from_utf8_lossy(&code.stdout), "201", "PUT accepted");
}

#[test]
fn a_waiting_upload_left_by_a_killed_daemon_is_found_and_finished_without_a_mount() {
    if !new_enough() {
        eprintln!("rclone 1.76.0 or newer is not first on PATH; skipping");
        return;
    }
    let base = std::env::temp_dir().join(format!("esp-servecheck-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (dst, cache, cfgdir, run) = (
        base.join("dst"),
        base.join("cache"),
        base.join("cfg"),
        base.join("run"),
    );
    for d in [&dst, &cache, &cfgdir] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(
        cfgdir.join("rclone.conf"),
        format!(
            "[tgt]\ntype = alias\nremote = {}\n\n[broken]\ntype = sftp\nhost = 127.0.0.1\nport = 1\nuser = nobody\n",
            dst.display()
        ),
    )
    .unwrap();
    std::env::set_var("RCLONE_CONFIG", cfgdir.join("rclone.conf"));
    std::env::set_var("RCLONE_CACHE_DIR", &cache);
    std::env::set_var("XDG_RUNTIME_DIR", &run);
    std::fs::create_dir_all(&run).unwrap();
    // Everything Oortery writes goes under the test folder; the real ones must not change.
    let real_home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    let real_before = snapshot(&real_home);
    std::env::set_var("XDG_DATA_HOME", base.join("data"));
    std::env::set_var("XDG_CONFIG_HOME", base.join("config"));
    std::env::set_var("XDG_STATE_HOME", base.join("state"));

    // 3 MB of data, left waiting in the cache by a daemon that is then SIGKILLed.
    let src = base.join("movie.bin");
    let data: Vec<u8> = (0..3_000_000u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    std::fs::write(&src, &data).unwrap();
    let rcd1 = Rcd::start().expect("first rcd");
    leave_waiting(
        rcd1.port(),
        "tgt:films",
        &base.join("put.sock"),
        &src,
        "movie.bin",
    );
    let pid = rcd1.pid().expect("pid");
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    std::thread::sleep(Duration::from_millis(500));
    drop(rcd1);
    assert!(
        !dst.join("films").join("movie.bin").exists(),
        "not uploaded yet"
    );

    // A fresh daemon. The serve-check opens a VFS for the fs (no mount), rclone reloads its cache and
    // reports the file as waiting; the server stays up so rclone finishes it.
    let rcd = Rcd::start().expect("second rcd");
    let port = rcd.port();
    let check = serve_check(port, "tgt:films", true);
    match &check.pending {
        Pending::Waiting { files, .. } => assert_eq!(*files, 1),
        other => panic!("expected Waiting, got {other:?}"),
    }
    let id = check
        .serve_id
        .clone()
        .expect("server kept while uploads wait");
    assert!(check.cache_path.is_some(), "rclone reported its cache path");
    // The socket lives in our private run dir, and the only TCP listener is rcd itself.
    let sockets: Vec<PathBuf> = std::fs::read_dir(run.join("oortery"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(sockets.len(), 1, "{sockets:?}");

    // rclone finishes the upload; the queue drains; the file arrives intact.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (q, st) = ask_vfs(port, "tgt:films").expect("vfs answers");
        let p = esp_core::pending::judge(&q, &st, 0, true);
        if p.is_clear() {
            break;
        }
        assert!(Instant::now() < deadline, "never drained: {p:?}");
        std::thread::sleep(Duration::from_millis(500));
    }
    let landed = dst.join("films").join("movie.bin");
    assert_eq!(sha256(&landed), sha256(&src), "byte-identical");

    // A second check now reads Clear and leaves nothing running.
    stop_serve(port, &id).expect("stop");
    let again = serve_check(port, "tgt:films", true);
    assert_eq!(again.pending, Pending::Clear, "{again:?}");
    assert!(again.serve_id.is_none());
    assert!(
        list_serves(port).unwrap().is_empty(),
        "no server left running"
    );

    // Free the drained cache the rclone way: rclone's cleaner evicts the uploaded copy; nothing is left
    // running. (The copy lives under the cache root rclone reported; it must be gone afterwards.)
    let reported = check.cache_path.clone().unwrap();
    let before = std::fs::read_dir(&reported).map(|d| d.count()).unwrap_or(0);
    assert!(
        before > 0,
        "the uploaded file is still cached before eviction"
    );
    esp_core::pending::evict_cache(port, "tgt:films").expect("evict");
    let after = std::fs::read_dir(&reported).map(|d| d.count()).unwrap_or(0);
    assert_eq!(after, 0, "rclone evicted the clean copy");
    assert!(list_serves(port).unwrap().is_empty());

    // A remote rclone cannot open, and one that does not exist: Unknown with rclone's words, never Clear.
    match serve_check(port, "broken:", true).pending {
        Pending::Unknown { why } => assert!(!why.is_empty()),
        other => panic!("broken remote must be Unknown, got {other:?}"),
    }
    match serve_check(port, "nosuchremote:", true).pending {
        Pending::Unknown { why } => assert!(why.contains("nosuchremote"), "{why}"),
        other => panic!("missing remote must be Unknown, got {other:?}"),
    }
    assert!(
        list_serves(port).unwrap().is_empty(),
        "failed checks leave no server"
    );

    // The clean-quit decision (T3). The ledger starts with both remotes Unchecked.
    esp_core::session::start(&["tgt".to_string(), "broken".to_string()]).unwrap();
    let tgt = esp_core::session::fs_for("tgt");
    let c = serve_check(port, &tgt, false);
    assert_eq!(c.pending, Pending::Clear, "{c:?}");
    esp_core::session::record_serve_check(&tgt, &c);
    // "broken" was never checked: the switch waits and says why.
    let held = esp_core::session::close(port);
    assert!(held.engine_ok);
    assert!(held.switched_to.is_none());
    assert!(
        held.held_by.iter().any(|h| h.starts_with("broken")),
        "{:?}",
        held.held_by
    );
    assert!(esp_core::cachedir::recorded_root().is_none());
    // The person says they never use "broken" with Oortery (it was never mounted or served).
    esp_core::ledger::update(|l| l.exclude("broken").is_ok()).unwrap();
    let done = esp_core::session::close(port);
    let root = done.switched_to.clone().expect("switched");
    assert!(root.starts_with(base.join("data")), "{root:?}");
    assert_eq!(
        esp_core::cachedir::root_for_this_session(),
        Some(root.clone())
    );
    drop(rcd);

    // The next engine starts on the recorded root, and rclone confirms it.
    let next = Rcd::start_with(&esp_core::RcdOpts {
        cache_dir: esp_core::cachedir::root_for_this_session(),
        ..Default::default()
    })
    .expect("rcd on the new root");
    let paths = rc_at_timeout(
        next.port(),
        "config/paths",
        serde_json::json!({}),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        paths["cache"].as_str(),
        Some(root.to_string_lossy().as_ref())
    );
    esp_core::session::end();
    // The next engine logs where Oortery keeps its logs, which is under the test folder too.
    let logged = Rcd::start_with(&esp_core::RcdOpts {
        cache_dir: esp_core::cachedir::root_for_this_session(),
        log_dir: esp_core::rclonelog::log_dir(),
        ..Default::default()
    })
    .expect("rcd with logs");
    assert!(esp_core::rclonelog::log_dir().unwrap().starts_with(&base));
    drop(logged);
    drop(next);
    assert_eq!(
        snapshot(&real_home),
        real_before,
        "nothing under the real home's Oortery folders was created or changed"
    );
    let _ = std::fs::remove_dir_all(&base);
}
