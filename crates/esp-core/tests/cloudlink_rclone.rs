//! The cloud link against a real `rclone rcd` (bisync via rc), local folder to a local "cloud"
//! folder. Proves the options Oortery sends behave as the design says. Skips without rclone >= 1.76.

use esp_core::cloudlink::{write_filters, Caps, Link, Resync};
use esp_core::engine::Rcd;
use std::path::{Path, PathBuf};

fn rclone_ok() -> bool {
    std::process::Command::new("rclone")
        .arg("version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("v1.76"))
        .unwrap_or(false)
}

struct Env {
    root: PathBuf,
    local: PathBuf,
    cloud: PathBuf,
    rcd: Rcd,
    caps: Caps,
}

impl Env {
    fn new(tag: &str) -> Env {
        let root = std::env::temp_dir().join(format!("oortery-link-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (local, cloud) = (root.join("local/Vault"), root.join("cloud/Vault"));
        std::fs::create_dir_all(&local).unwrap();
        std::fs::create_dir_all(&cloud).unwrap();
        // bisync's access check needs its marker on both sides.
        std::fs::create_dir_all(local.join(".oortery")).unwrap();
        std::fs::write(local.join(".oortery/oortery-check"), b"").unwrap();
        std::fs::create_dir_all(cloud.join(".oortery")).unwrap();
        std::fs::write(cloud.join(".oortery/oortery-check"), b"").unwrap();
        write_filters(&root.join("filters.txt")).unwrap();
        let rcd = Rcd::start().unwrap();
        let caps = esp_core::cloudlink::caps_at(&rcd, cloud.to_str().unwrap()).unwrap();
        Env {
            root,
            local,
            cloud,
            rcd,
            caps,
        }
    }

    fn link(&self, stamp: &str) -> Link {
        Link {
            local: self.local.to_string_lossy().into(),
            cloud: self.cloud.to_string_lossy().into(),
            local_archive: self
                .root
                .join(format!("local/Vault/.oortery/archive/{stamp}"))
                .to_string_lossy()
                .into(),
            cloud_archive: self
                .root
                .join(format!("cloud/Vault/.oortery/archive/{stamp}"))
                .to_string_lossy()
                .into(),
            filters_file: self.root.join("filters.txt").to_string_lossy().into(),
            workdir: self.root.join("bisync").to_string_lossy().into(),
            max_delete_pct: 20,
            caps: self.caps.clone(),
        }
    }

    fn bisync(&self, stamp: &str, resync: Option<Resync>) -> anyhow::Result<serde_json::Value> {
        self.rcd.rc(
            "sync/bisync",
            self.link(stamp).bisync_params(resync, false, None),
        )
    }
}

fn write_at(p: &Path, body: &[u8], secs_ago: u64) {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(p, body).unwrap();
    let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs_ago);
    let f = std::fs::File::options().write(true).open(p).unwrap();
    f.set_modified(t).unwrap();
}

fn read(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap_or_default()
}

#[test]
fn first_run_keeps_every_version_and_later_runs_flow_both_ways() {
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("flow");
    assert!(e.caps.modtime && e.caps.server_move_or_copy, "{:?}", e.caps);

    // Owner's case: the cloud (record) has a newer doc and a cloud-only file; the device has an
    // older doc and its own new file.
    write_at(&e.local.join("doc.c9r"), b"old local", 3600);
    write_at(&e.cloud.join("doc.c9r"), b"newer in cloud", 60);
    write_at(&e.cloud.join("d/only-cloud.c9r"), b"c", 60);
    write_at(&e.local.join("only-local.c9r"), b"l", 60);

    // Dry run first changes nothing.
    e.rcd
        .rc(
            "sync/bisync",
            e.link("s0").bisync_params(Some(Resync::Record), true, None),
        )
        .expect("dry run");
    assert_eq!(read(&e.local.join("doc.c9r")), b"old local");

    e.bisync("s1", Some(Resync::Record)).expect("first run");
    assert_eq!(
        read(&e.local.join("doc.c9r")),
        b"newer in cloud",
        "record's newer version wins"
    );
    assert_eq!(read(&e.local.join("d/only-cloud.c9r")), b"c");
    assert_eq!(read(&e.cloud.join("only-local.c9r")), b"l");
    let lost = e.root.join("local/Vault/.oortery/archive/s1/doc.c9r");
    assert_eq!(
        read(&lost),
        b"old local",
        "the losing version is kept, dated, on its side"
    );

    // Normal run: an edit on the device goes up; the replaced cloud copy lands in the cloud archive.
    write_at(&e.local.join("doc.c9r"), b"edited here", 0);
    e.bisync("s2", None).expect("run 2");
    assert_eq!(read(&e.cloud.join("doc.c9r")), b"edited here");
    assert_eq!(
        read(&e.root.join("cloud/Vault/.oortery/archive/s2/doc.c9r")),
        b"newer in cloud"
    );

    // An edit made directly in the cloud comes down.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write_at(
        &e.cloud.join("d/only-cloud.c9r"),
        b"edited in the cloud app",
        0,
    );
    e.bisync("s3", None).expect("run 3");
    assert_eq!(
        read(&e.local.join("d/only-cloud.c9r")),
        b"edited in the cloud app"
    );

    // A conflict: both sides changed. The newer keeps the real name, the other is renamed with the
    // extension kept (so Cryptomator's resolver can read it).
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write_at(&e.local.join("doc.c9r"), b"device edit", 30);
    write_at(&e.cloud.join("doc.c9r"), b"cloud edit, newer", 0);
    e.bisync("s4", None).expect("run 4");
    assert_eq!(read(&e.local.join("doc.c9r")), b"cloud edit, newer");
    let renamed: Vec<String> = std::fs::read_dir(&e.local)
        .unwrap()
        .filter_map(|d| d.ok().map(|d| d.file_name().to_string_lossy().into_owned()))
        .filter(|n| n.contains("sync-conflict"))
        .collect();
    assert_eq!(renamed.len(), 1, "{renamed:?}");
    assert!(
        renamed[0].starts_with("doc.sync-conflict-") && renamed[0].ends_with(".c9r"),
        "{renamed:?}"
    );
    assert_eq!(read(&e.local.join(&renamed[0])), b"device edit");
    assert!(
        e.cloud.join(&renamed[0]).exists(),
        "both sides end with both versions"
    );

    // Syncthing internals never reach the cloud.
    std::fs::create_dir_all(e.local.join(".stfolder")).unwrap();
    write_at(&e.local.join("x.partial"), b"p", 0);
    e.bisync("s5", None).expect("run 5");
    assert!(!e.cloud.join(".stfolder").exists() && !e.cloud.join("x.partial").exists());

    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

#[test]
fn deleting_too_much_stops_before_any_change() {
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("maxdel");
    for i in 0..10 {
        write_at(&e.local.join(format!("f{i}.c9r")), b"x", 60);
    }
    e.bisync("s1", Some(Resync::Record)).expect("first run");
    for i in 0..6 {
        std::fs::remove_file(e.local.join(format!("f{i}.c9r"))).unwrap();
    }
    assert!(e.bisync("s2", None).is_err(), "over the limit must stop");
    assert_eq!(
        std::fs::read_dir(&e.cloud).unwrap().count(),
        11,
        "nothing deleted in the cloud"
    );
    // Allow: raise maxDelete for one run (never force).
    e.rcd
        .rc(
            "sync/bisync",
            e.link("s3").bisync_params(None, false, Some(100)),
        )
        .expect("allowed run");
    assert!(!e.cloud.join("f0.c9r").exists());
    assert!(
        e.root
            .join("cloud/Vault/.oortery/archive/s3/f0.c9r")
            .exists(),
        "deletes are archived"
    );
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

#[test]
fn copy_only_keeps_what_it_replaces() {
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("copy");
    write_at(&e.local.join("a.c9r"), b"new", 0);
    write_at(&e.cloud.join("a.c9r"), b"old", 3600);
    write_at(&e.cloud.join("cloud-only.c9r"), b"z", 60);
    e.rcd
        .rc("sync/sync", e.link("s1").copy_only_params(false))
        .expect("copy only");
    assert_eq!(read(&e.cloud.join("a.c9r")), b"new");
    assert_eq!(
        read(&e.root.join("cloud/Vault/.oortery/archive/s1/a.c9r")),
        b"old"
    );
    assert_eq!(
        read(
            &e.root
                .join("cloud/Vault/.oortery/archive/s1/cloud-only.c9r")
        ),
        b"z"
    );
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

#[test]
fn guards_read_bisync_listings_and_look_files_up_directly() {
    use esp_core::linkguard::{after_run, before_run, read_listing_file, stat_exists, Guard};
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("guard");
    write_at(&e.local.join("a.c9r"), b"a", 60);
    write_at(&e.local.join("sub/b.c9r"), b"b", 60);
    let reply = e.bisync("s1", Some(Resync::Record)).expect("first run");
    let l1 = read_listing_file(reply["listing1"].as_str().unwrap()).unwrap();
    let l2 = read_listing_file(reply["listing2"].as_str().unwrap()).unwrap();
    let cloud = e.cloud.to_str().unwrap();

    assert!(stat_exists(&e.rcd, cloud, "sub/b.c9r").unwrap());
    assert!(!stat_exists(&e.rcd, cloud, "nope.c9r").unwrap());
    assert_eq!(after_run(&e.rcd, cloud, &l1).unwrap(), Guard::Ok);
    assert_eq!(before_run(&e.rcd, cloud, &l2).unwrap(), Guard::Ok);

    // A real delete in the cloud is confirmed (the lookup finds nothing), so the guard lets it run.
    std::fs::remove_file(e.cloud.join("a.c9r")).unwrap();
    assert_eq!(before_run(&e.rcd, cloud, &l2).unwrap(), Guard::Ok);
    // A name the cloud lost (simulated by removing it after upload) is caught after the run.
    assert_eq!(
        after_run(&e.rcd, cloud, &l1).unwrap(),
        Guard::NamesLost(vec!["a.c9r".into()])
    );
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

#[test]
fn one_updater_per_cloud_and_its_run_records_listings() {
    use esp_core::cloudlink::Mode;
    use esp_core::updater::{read_lease, run_cloud, CloudOutcome, LinkState};
    use std::time::Duration;
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("lease");
    write_at(&e.local.join("a.c9r"), b"a", 60);
    // First run (resync) as in step 8, then normal runs through run_cloud.
    e.bisync("s0", Some(Resync::Record)).expect("first run");
    let scratch = e.root.join("scratch");
    let link = e.link("s1");
    let mut st = LinkState {
        key: "t".into(),
        ..Default::default()
    };

    let a = run_cloud(
        &e.rcd,
        &link,
        Mode::TwoWay,
        ("DEV-A", "Desk"),
        &mut st,
        &scratch,
        Duration::from_secs(60),
    );
    assert_eq!(a, CloudOutcome::Done);
    let lease = read_lease(&e.rcd, &link, &scratch)
        .unwrap()
        .expect("lease written");
    assert_eq!(lease.device_id, "DEV-A");
    assert!(lease.last_ok.is_some());
    assert!(st.listing1.is_some() && st.listing2.is_some(), "{st:?}");

    // Another computer stands down while A holds an active lease.
    let mut st_b = LinkState {
        key: "b".into(),
        ..Default::default()
    };
    let b = run_cloud(
        &e.rcd,
        &link,
        Mode::TwoWay,
        ("DEV-B", "Laptop"),
        &mut st_b,
        &scratch.join("b"),
        Duration::from_secs(60),
    );
    assert_eq!(
        b,
        CloudOutcome::StoodDown {
            holder: "Desk".into()
        }
    );

    // A's next run carries a local edit up and passes both guards.
    write_at(&e.local.join("a.c9r"), b"edited", 0);
    let again = run_cloud(
        &e.rcd,
        &link,
        Mode::TwoWay,
        ("DEV-A", "Desk"),
        &mut st,
        &scratch,
        Duration::from_secs(60),
    );
    assert_eq!(again, CloudOutcome::Done);
    assert_eq!(read(&e.cloud.join("a.c9r")), b"edited");
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

#[test]
fn handover_moves_the_lease_and_verify_reports_differences() {
    use esp_core::cloudlink::Mode;
    use esp_core::updater::{hand_over, read_lease, run_cloud, verify, CloudOutcome, LinkState};
    use std::time::Duration;
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("handover");
    write_at(&e.local.join("a.c9r"), b"a", 60);
    e.bisync("s0", Some(Resync::Record)).expect("first run");
    let scratch = e.root.join("scratch");
    let link = e.link("s1");
    let mut st = LinkState {
        key: "h".into(),
        ..Default::default()
    };
    assert_eq!(
        run_cloud(
            &e.rcd,
            &link,
            Mode::TwoWay,
            ("DEV-A", "Desk"),
            &mut st,
            &scratch,
            Duration::from_secs(60)
        ),
        CloudOutcome::Done
    );
    assert!(verify(&e.rcd, &link).unwrap().clean());

    // B takes over with the person's yes; A then stands down.
    let got = hand_over(
        &e.rcd,
        std::slice::from_ref(&link),
        ("DEV-B", "Laptop"),
        &scratch.join("b"),
        Duration::from_millis(500),
    );
    assert!(matches!(got[0], Ok(true)));
    assert_eq!(
        read_lease(&e.rcd, &link, &scratch)
            .unwrap()
            .unwrap()
            .device_id,
        "DEV-B"
    );
    assert_eq!(
        run_cloud(
            &e.rcd,
            &link,
            Mode::TwoWay,
            ("DEV-A", "Desk"),
            &mut st,
            &scratch,
            Duration::from_secs(60)
        ),
        CloudOutcome::StoodDown {
            holder: "Laptop".into()
        }
    );

    // Verify names a file that differs between the folder and the cloud.
    write_at(&e.cloud.join("a.c9r"), b"tampered", 0);
    let r = verify(&e.rcd, &link);
    match r {
        Ok(rep) => assert_eq!(rep.differ, vec!["a.c9r".to_string()]),
        Err(err) => panic!("verify should report, not fail: {err:#}"),
    }
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

#[test]
fn archive_purge_removes_only_old_dated_folders_never_the_lease() {
    use esp_core::updater::purge_archives;
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("purge");
    let arch = e.root.join("cloud/Vault/.oortery/archive");
    for d in ["2000-01-01_000000", "2099-01-01_000000"] {
        write_at(&arch.join(d).join("x.c9r"), b"x", 0);
    }
    write_at(&arch.join("updater.json"), b"{}", 0);
    let purged = purge_archives(&e.rcd, arch.to_str().unwrap()).unwrap();
    assert_eq!(purged, vec!["2000-01-01_000000".to_string()]);
    assert!(!arch.join("2000-01-01_000000").exists());
    assert!(arch.join("2099-01-01_000000/x.c9r").exists());
    assert!(
        arch.join("updater.json").exists(),
        "the lease is never touched"
    );
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

#[test]
fn first_run_on_the_owners_case_loses_nothing_and_revives_nothing() {
    use esp_core::cloudlink::Mode;
    use esp_core::firstrun::{preview, run_first};
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("first");
    // A second cloud (stale backup) next to the record.
    let other = e.root.join("other/Vault");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::create_dir_all(other.join(".oortery")).unwrap();
    std::fs::write(other.join(".oortery/oortery-check"), b"").unwrap();

    // Record: newer doc, a record-only file.
    write_at(&e.cloud.join("doc.c9r"), b"master v3", 600);
    write_at(&e.cloud.join("rec-only.c9r"), b"r", 600);
    // Device: stale doc, a new-work file (upload) and a long-deleted file (set aside).
    write_at(&e.local.join("doc.c9r"), b"stale v1", 9000);
    write_at(&e.local.join("new-work.c9r"), b"w", 60);
    write_at(&e.local.join("long-deleted.c9r"), b"old", 90000);
    // Other cloud: stale doc with a LATER date than the record, plus a file deleted long ago.
    write_at(&other.join("doc.c9r"), b"stale but later-dated", 10);
    write_at(&other.join("zombie.c9r"), b"z", 90000);

    let record = e.link("first");
    let mut other_link = e.link("first");
    other_link.cloud = other.to_string_lossy().into();
    other_link.cloud_archive = e
        .root
        .join("other/Vault/.oortery/archive/first")
        .to_string_lossy()
        .into();
    other_link.workdir = e.root.join("bisync-other").to_string_lossy().into();

    let p = preview(&e.rcd, &record).unwrap();
    assert_eq!(p.only_cloud, vec!["rec-only.c9r".to_string()]);
    let mut here = p.only_here.clone();
    here.sort();
    assert_eq!(
        here,
        vec!["long-deleted.c9r".to_string(), "new-work.c9r".to_string()]
    );
    assert_eq!(p.differ, vec!["doc.c9r".to_string()]);
    assert_eq!(
        read(&e.local.join("doc.c9r")),
        b"stale v1",
        "preview changes nothing"
    );

    let rep = run_first(
        &e.rcd,
        (&record, Mode::TwoWay),
        &[(other_link, Mode::TwoWay)],
        &["long-deleted.c9r".into()],
        "first",
    )
    .unwrap();
    assert_eq!(rep.set_aside, vec!["long-deleted.c9r".to_string()]);
    assert!(rep.still_differ.is_empty(), "{:?}", rep.still_differ);

    for side in [&e.local, &e.cloud, &other] {
        assert_eq!(
            read(&side.join("doc.c9r")),
            b"master v3",
            "record's version everywhere: {side:?}"
        );
        assert_eq!(read(&side.join("rec-only.c9r")), b"r");
        assert_eq!(read(&side.join("new-work.c9r")), b"w");
        assert!(
            !side.join("long-deleted.c9r").exists(),
            "set aside, not uploaded"
        );
        assert!(
            !side.join("zombie.c9r").exists(),
            "a stale cloud's deleted file never comes back"
        );
    }
    // Nothing lost: every loser is kept, dated, on its own side.
    assert_eq!(
        read(&e.root.join("local/Vault/.oortery/archive/first/doc.c9r")),
        b"stale v1"
    );
    assert_eq!(
        read(
            &e.root
                .join("local/Vault/.oortery/archive/first/long-deleted.c9r")
        ),
        b"old"
    );
    assert_eq!(
        read(&e.root.join("other/Vault/.oortery/archive/first/doc.c9r")),
        b"stale but later-dated"
    );
    assert_eq!(
        read(&e.root.join("other/Vault/.oortery/archive/first/zombie.c9r")),
        b"z"
    );
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

#[test]
fn an_existing_mirror_job_now_keeps_what_it_replaces_or_deletes() {
    use esp_core::jobs::{Endpoint, Job, Schedule, SyncMode};
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("mirror");
    let (src, dst) = (e.root.join("src"), e.root.join("backup/Photos"));
    write_at(&src.join("a.jpg"), b"new a", 0);
    write_at(&dst.join("a.jpg"), b"old a", 600);
    write_at(&dst.join("gone.jpg"), b"deleted at source", 600);
    let job = Job {
        id: "m".into(),
        name: "m".into(),
        src: Endpoint::local(src.to_string_lossy()),
        dst: Endpoint::local(dst.to_string_lossy()),
        mode: SyncMode::Mirror,
        schedule: Schedule::default(),
        last_run: None,
        at: None,
    };
    let id = e.rcd.start_job(&job, "mirror-test").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let st = e.rcd.job_status(id).unwrap();
        if st.finished {
            assert!(st.success, "{}", st.error);
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert_eq!(read(&dst.join("a.jpg")), b"new a");
    assert!(!dst.join("gone.jpg").exists());
    let arch = e.root.join("backup/Photos/.oortery/archive");
    let stamp = std::fs::read_dir(&arch)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(read(&stamp.join("a.jpg")), b"old a");
    assert_eq!(read(&stamp.join("gone.jpg")), b"deleted at source");
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

/// Cryptomator vault shapes (format 8): a folder's `dir.c9r` and a long name's `.c9s/contents.c9r`.
/// A conflict on either must leave the winner under its real name (else the folder or file would
/// vanish from the vault) and keep the other as a renamed copy (A9, A4).
#[test]
fn vault_conflicts_keep_the_real_name_for_dir_and_shortened_files() {
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("vault");
    let dir = "d/AB/CDEFG/xyz.c9r/dir.c9r";
    let long = "d/AB/CDEFG/longname.c9s/contents.c9r";
    write_at(&e.local.join(dir), b"dirid-1", 600);
    write_at(&e.local.join(long), b"v1", 600);
    e.bisync("s1", Some(Resync::Record)).expect("first run");

    std::thread::sleep(std::time::Duration::from_millis(1100));
    write_at(&e.local.join(dir), b"dirid-local", 30);
    write_at(&e.cloud.join(dir), b"dirid-cloud-newer", 0);
    write_at(&e.local.join(long), b"local-newer", 0);
    write_at(&e.cloud.join(long), b"cloud", 30);
    e.bisync("s2", None).expect("conflict run");

    for side in [&e.local, &e.cloud] {
        assert_eq!(
            read(&side.join(dir)),
            b"dirid-cloud-newer",
            "dir.c9r keeps its name: {side:?}"
        );
        assert_eq!(
            read(&side.join(long)),
            b"local-newer",
            "contents.c9r keeps its name: {side:?}"
        );
        let dir_parent = side.join("d/AB/CDEFG/xyz.c9r");
        let renamed: Vec<_> = std::fs::read_dir(&dir_parent)
            .unwrap()
            .filter_map(|x| x.ok().map(|x| x.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.contains("sync-conflict"))
            .collect();
        assert_eq!(renamed.len(), 1, "{renamed:?}");
        assert!(renamed[0].starts_with("dir.sync-conflict-") && renamed[0].ends_with(".c9r"));
    }
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}

/// A35: after a first run and one update, nothing Oortery writes exists outside the folder on either
/// side, Oortery's own `.oortery` holds only its own things and travels nowhere, and a person's own
/// `sub/.oortery` syncs like any other file.
#[test]
fn oorterys_own_files_stay_inside_the_folder() {
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("clean");
    write_at(&e.local.join("doc.c9r"), b"v1", 600);
    write_at(&e.local.join("sub/.oortery/mine.txt"), b"person's own", 600);
    e.bisync("s1", Some(Resync::Record)).expect("first run");
    write_at(&e.local.join("doc.c9r"), b"v2", 10);
    std::fs::remove_file(e.local.join("sub/.oortery/mine.txt")).ok();
    write_at(
        &e.local.join("sub/.oortery/mine.txt"),
        b"person's own v2",
        5,
    );
    e.bisync("s2", None).expect("update");

    let names = |d: &Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|x| x.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    // Nothing beside either folder.
    assert_eq!(names(&e.root.join("local")), vec!["Vault"]);
    assert_eq!(names(&e.root.join("cloud")), vec!["Vault"]);
    // Inside, only Oortery's own entries in its folder; the replaced doc is in the archive.
    // (this side replaced nothing, so it may have no archive yet)
    assert!(names(&e.local.join(".oortery"))
        .iter()
        .all(|n| n == "archive" || n == "oortery-check"));
    assert!(e.local.join(".oortery/oortery-check").exists());
    assert_eq!(
        names(&e.cloud.join(".oortery")),
        vec!["archive", "oortery-check"]
    );
    assert_eq!(
        read(&e.cloud.join(".oortery/archive/s2/doc.c9r")),
        b"v1",
        "the replaced version is kept inside the cloud folder"
    );
    // The archive never travelled to the other side as data.
    assert!(!e.local.join(".oortery/archive/s2/doc.c9r").exists());
    // A person's own sub/.oortery is synced, not hidden.
    assert_eq!(
        read(&e.cloud.join("sub/.oortery/mine.txt")),
        b"person's own v2"
    );
    let _ = std::fs::remove_dir_all(&e.root);
}

/// Owner-found 2026-12-20 (Proton set to Copy only as the copy of record): the first run must not
/// use bisync for a Copy only record (it has no access marker there, by design, so bisync's check
/// aborted). Design step 8 / A29: bring down what is newer or missing (keeping what it replaces in
/// the local archive), then send this folder up; nothing deleted, no marker needed in the cloud.
#[test]
fn a_copy_only_record_first_run_copies_down_then_up_without_bisync() {
    use esp_core::cloudlink::Mode;
    use esp_core::firstrun::run_first;
    if !rclone_ok() {
        eprintln!("rclone 1.76 not on PATH; skipping");
        return;
    }
    let e = Env::new("copyonly");
    // A Copy only cloud never gets Oortery's access marker.
    std::fs::remove_file(e.cloud.join(".oortery/oortery-check")).unwrap();
    write_at(&e.cloud.join("doc.c9r"), b"record newer", 60);
    write_at(&e.cloud.join("rec-only.c9r"), b"r", 60);
    write_at(&e.local.join("doc.c9r"), b"device older", 9000);
    write_at(&e.local.join("new-work.c9r"), b"w", 30);

    let rep = run_first(
        &e.rcd,
        (&e.link("first"), Mode::CopyOnly),
        &[],
        &[],
        "first",
    )
    .unwrap();
    assert!(rep.still_differ.is_empty(), "{:?}", rep.still_differ);
    for side in [&e.local, &e.cloud] {
        assert_eq!(read(&side.join("doc.c9r")), b"record newer", "{side:?}");
        assert_eq!(read(&side.join("rec-only.c9r")), b"r", "{side:?}");
        assert_eq!(read(&side.join("new-work.c9r")), b"w", "{side:?}");
    }
    assert_eq!(
        read(&e.local.join(".oortery/archive/first/doc.c9r")),
        b"device older",
        "the replaced device version is kept in the local archive"
    );
    assert!(
        !e.cloud.join(".oortery/oortery-check").exists(),
        "no access marker was needed or placed in the Copy only cloud"
    );
    drop(e.rcd);
    let _ = std::fs::remove_dir_all(&e.root);
}
