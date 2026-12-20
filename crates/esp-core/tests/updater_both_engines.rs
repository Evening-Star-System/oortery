//! A full updater run with both real engines: Syncthing 2.1.7 holds the Shared folder, rclone 1.76.1
//! bisyncs it to a local "cloud". Skips when either engine is missing.

use esp_core::cloudlink::{caps_at, write_filters, Link, Mode, Resync};
use esp_core::engine::Rcd;
use esp_core::p2p::{syncthing_path, Syncthingd};
use esp_core::updater::{recover_paused, run, CloudOutcome, LinkState};

fn rclone_176() -> bool {
    std::process::Command::new("rclone")
        .arg("version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("v1.76"))
        .unwrap_or(false)
}

#[test]
fn a_run_settles_pauses_syncs_and_always_resumes() {
    if syncthing_path().is_none() || !rclone_176() {
        eprintln!("syncthing or rclone 1.76 missing; skipping");
        return;
    }
    let root = std::env::temp_dir().join(format!("oortery-upd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::env::set_var("XDG_CONFIG_HOME", root.join("cfg"));
    let st = Syncthingd::start().unwrap();
    let local = root.join("Vault");
    st.ctl()
        .create_shared_folder("vault", "Vault", &local)
        .unwrap();
    std::fs::write(local.join("doc.c9r"), b"hello").unwrap();
    std::fs::create_dir_all(local.join(".oortery")).unwrap();
    std::fs::write(local.join(".oortery/oortery-check"), b"").unwrap();
    let cloud = root.join("cloud/Vault");
    std::fs::create_dir_all(&cloud).unwrap();
    std::fs::create_dir_all(cloud.join(".oortery")).unwrap();
    std::fs::write(cloud.join(".oortery/oortery-check"), b"").unwrap();
    write_filters(&root.join("filters.txt")).unwrap();

    let rcd = Rcd::start().unwrap();
    let link = Link {
        local: local.to_string_lossy().into(),
        cloud: cloud.to_string_lossy().into(),
        local_archive: root
            .join("Vault/.oortery/archive/s1")
            .to_string_lossy()
            .into(),
        cloud_archive: root
            .join("cloud/Vault/.oortery/archive/s1")
            .to_string_lossy()
            .into(),
        filters_file: root.join("filters.txt").to_string_lossy().into(),
        workdir: root.join("bisync").to_string_lossy().into(),
        max_delete_pct: 20,
        caps: caps_at(&rcd, cloud.to_str().unwrap()).unwrap(),
    };
    rcd.rc(
        "sync/bisync",
        link.bisync_params(Some(Resync::Record), false, None),
    )
    .unwrap();

    let scratch = root.join("scratch");
    std::fs::write(local.join("doc.c9r"), b"edited").unwrap();
    let mut clouds = vec![(
        link,
        Mode::TwoWay,
        LinkState {
            key: "v".into(),
            ..Default::default()
        },
    )];
    let out = run(
        &st.ctl(),
        &rcd,
        "vault",
        &mut clouds,
        ("DEV-A", "Desk"),
        &scratch,
    )
    .unwrap();
    assert_eq!(out, vec![CloudOutcome::Done]);
    assert_eq!(std::fs::read(cloud.join("doc.c9r")).unwrap(), b"edited");
    assert!(!st.ctl().folder_paused("vault").unwrap(), "always resumed");
    assert!(
        !cloud.join(".stignore").exists() && !cloud.join(".stfolder").exists(),
        "no Syncthing internals in the cloud"
    );

    // A crash mid-run leaves the folder paused with its marker: start-up recovery resumes it.
    st.ctl().set_folder_paused("vault", true).unwrap();
    std::fs::write(scratch.join("paused-vault"), b"").unwrap();
    assert_eq!(
        recover_paused(&st.ctl(), &scratch),
        vec!["vault".to_string()]
    );
    assert!(!st.ctl().folder_paused("vault").unwrap());

    drop(st);
    drop(rcd);
    std::env::remove_var("XDG_CONFIG_HOME");
    let _ = std::fs::remove_dir_all(&root);
}
