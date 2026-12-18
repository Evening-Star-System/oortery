//! Quit safety against a real `rclone rcd` and a real FUSE mount: what is still uploading is seen,
//! a wedged daemon cannot hang the check, and stopping the daemon leaves no stale mount even when the
//! mount is busy. Skips (passes) when rclone or FUSE is missing.

use esp_core::engine::{rc_at_timeout, Rcd};
use esp_core::pending::{check_mounts, MountCheck};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn have_rclone_and_fuse() -> bool {
    let rclone = std::process::Command::new("rclone")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    rclone && Path::new("/dev/fuse").exists()
}

fn in_kernel_mounts(point: &Path) -> bool {
    let want = point.to_string_lossy().into_owned();
    std::fs::read_to_string("/proc/self/mounts")
        .unwrap_or_default()
        .lines()
        .any(|l| l.split(' ').nth(1) == Some(want.as_str()))
}

fn known(port: u16) -> esp_core::pending::MountState {
    let checks = check_mounts(port).expect("daemon reachable");
    assert_eq!(checks.len(), 1, "one mount: {checks:?}");
    match checks.into_iter().next().unwrap() {
        MountCheck::Known(s) => s,
        other => panic!("mount could not be checked: {other:?}"),
    }
}

fn wait_idle(port: u16, secs: u64) -> esp_core::pending::MountState {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let s = known(port);
        if s.is_idle() {
            return s;
        }
        assert!(Instant::now() < deadline, "queue never drained: {s:?}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[test]
fn a_wedged_daemon_cannot_hang_the_check() {
    if !have_rclone_and_fuse() {
        eprintln!("rclone or FUSE missing; skipping");
        return;
    }
    // A socket that accepts and never answers: what a frozen daemon looks like to a client.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let t0 = Instant::now();
    let r = rc_at_timeout(
        port,
        "vfs/queue",
        serde_json::json!({}),
        Duration::from_secs(2),
    );
    assert!(r.is_err());
    assert!(
        t0.elapsed() < Duration::from_millis(3500),
        "{:?}",
        t0.elapsed()
    );
    drop(l);
}

#[test]
fn uploads_are_seen_drained_and_the_daemon_stops_clean() {
    if !have_rclone_and_fuse() {
        eprintln!("rclone or FUSE missing; skipping");
        return;
    }
    let root = std::env::temp_dir().join(format!("oortery-quit-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (remote, mnt, cache) = (root.join("remote"), root.join("Cloud"), root.join("cache"));
    for d in [&remote, &cache] {
        std::fs::create_dir_all(d).unwrap();
    }
    let conf = root.join("rclone.conf");
    std::fs::write(
        &conf,
        format!("[cloud]\ntype = alias\nremote = {}\n", remote.display()),
    )
    .unwrap();
    // Only this test touches these, and the daemon below inherits them.
    std::env::set_var("RCLONE_CONFIG", &conf);
    std::env::set_var("RCLONE_CACHE_DIR", &cache);

    let rcd = Rcd::start().unwrap();
    let port = rcd.port();
    esp_core::set_transfer_rate(port, "4M").unwrap();
    let point = mnt.to_string_lossy().into_owned();
    esp_core::mount(port, "cloud:", &point).unwrap();
    assert!(in_kernel_mounts(&mnt));

    // 1. A file saved into the mount is in the queue, named after the folder, then really arrives.
    let data: Vec<u8> = (0..40_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(mnt.join("movie.bin"), &data).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let s = loop {
        let s = known(port);
        if !s.queued.is_empty() {
            break s;
        }
        assert!(Instant::now() < deadline, "upload never queued");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(s.name, "Cloud");
    assert_eq!(s.queued[0].name, "movie.bin");
    assert_eq!(s.queued[0].size, 40_000_000);
    // The core/stats transfer for this upload carries the queue's name, and the glance matcher
    // assigns it to this folder. Record the fs strings rclone reports for an alias remote.
    let deadline = Instant::now() + Duration::from_secs(20);
    let t = loop {
        let act = esp_core::try_activity(port).expect("core/stats answers");
        if let Some(t) = act.transfers.into_iter().find(|t| t.is_mount_upload()) {
            break t;
        }
        assert!(
            Instant::now() < deadline,
            "upload never showed in core/stats"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    eprintln!(
        "captured srcFs={:?} dstFs={:?} mountFs={:?}",
        t.src_fs, t.dst_fs, s.fs
    );
    assert_eq!(t.name, "movie.bin");
    let checks = check_mounts(port).unwrap();
    let m = esp_core::glance::match_mount(&t, &checks).expect("matched to its folder");
    assert_eq!(m.mount_point, s.mount_point);
    wait_idle(port, 90);
    assert_eq!(std::fs::read(remote.join("movie.bin")).unwrap(), data);

    // 2. A file still being copied in is an open writer even though the queue is empty.
    {
        use std::io::Write;
        let mut f = std::fs::File::create(mnt.join("copying.bin")).unwrap();
        f.write_all(b"partial").unwrap();
        let s = known(port);
        assert!(s.writers >= 1, "{s:?}");
        assert!(!s.is_idle());
    }
    wait_idle(port, 60);

    // 3. Unmount mid-upload cancels it (the behaviour the quit dialog warns about), and the file is
    //    queued again when the folder is mounted again.
    std::fs::write(mnt.join("second.bin"), &data).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !known(port).queued.iter().any(|f| f.uploading) {
        assert!(Instant::now() < deadline, "second upload never started");
        std::thread::sleep(Duration::from_millis(200));
    }
    esp_core::unmount(port, &point).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        !remote.join("second.bin").exists(),
        "a cancelled upload leaves nothing"
    );
    esp_core::mount(port, "cloud:", &point).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !known(port).queued.iter().any(|f| f.name == "second.bin") {
        assert!(Instant::now() < deadline, "dirty file not re-queued");
        std::thread::sleep(Duration::from_millis(200));
    }
    esp_core::set_transfer_rate(port, "off").unwrap();
    wait_idle(port, 60);

    // T7: an idle unmount is Clean; with a process inside it is only Detached, and the point leaves
    // the kernel table once that process exits.
    assert_eq!(
        esp_core::unmount(port, &point).unwrap(),
        esp_core::Unmounted::Clean
    );
    assert!(!in_kernel_mounts(&mnt));
    esp_core::mount(port, "cloud:", &point).unwrap();
    let mut inside = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&mnt)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        esp_core::unmount(port, &point).unwrap(),
        esp_core::Unmounted::Detached
    );
    let _ = inside.kill();
    let _ = inside.wait();
    let deadline = Instant::now() + Duration::from_secs(10);
    while in_kernel_mounts(&mnt) {
        assert!(Instant::now() < deadline, "detached mount never left");
        std::thread::sleep(Duration::from_millis(200));
    }
    // rclone may still list the failed unmount while it shuts the VFS down; give it a moment, then
    // mount again for step 4.
    std::thread::sleep(Duration::from_secs(2));
    esp_core::mount(port, "cloud:", &point).unwrap();

    // 4. Stop the daemon while a process sits inside the mount (an open Files window): rclone cannot
    //    unmount a busy mount, so the stopper must detach the leftover. Drop must not block.
    let mut busy = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(&mnt)
        .spawn()
        .unwrap();
    let detached = rcd.shutdown(Duration::from_secs(10));
    assert!(!in_kernel_mounts(&mnt), "stale mount left behind");
    let _ = busy.kill();
    let _ = busy.wait();
    eprintln!("leftover mounts detached by the stopper: {detached}");

    let t0 = Instant::now();
    drop(rcd);
    assert!(t0.elapsed() < Duration::from_millis(100));

    // 5. Drop of a live daemon also returns at once and stops it in the background.
    let rcd2 = Rcd::start().unwrap();
    let port2 = rcd2.port();
    let t0 = Instant::now();
    drop(rcd2);
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "{:?}",
        t0.elapsed()
    );
    std::thread::sleep(Duration::from_secs(2));
    assert!(esp_core::rc_at(port2, "rc/noop", serde_json::json!({})).is_err());

    let _ = std::fs::remove_dir_all(&root);
    let _: PathBuf = root;
}
