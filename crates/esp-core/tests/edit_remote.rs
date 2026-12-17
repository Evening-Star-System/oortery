//! The Edit form's save path against a real rclone and a throwaway config: secrets that look
//! "already obscured" must still be stored obscured, a cleared setting must be cleared, and a blank
//! secret must keep its value. Skips (passes) when rclone is not installed.

use esp_core::EditField;
use std::process::Command;

fn have_rclone() -> bool {
    Command::new("rclone")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn stored(conf: &std::path::Path, key: &str) -> Option<String> {
    std::fs::read_to_string(conf).ok()?.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_string())
    })
}

fn reveal(obscured: &str) -> String {
    let out = Command::new("rclone")
        .args(["reveal", obscured])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn f(key: &str, value: &str, is_password: bool, secret: bool, original: &str) -> EditField {
    EditField {
        key: key.into(),
        value: value.into(),
        is_password,
        secret,
        original: original.into(),
    }
}

#[test]
fn edit_stores_secrets_obscured_clears_settings_and_keeps_blank_secrets() {
    if !have_rclone() {
        eprintln!("rclone not installed; skipping");
        return;
    }
    let dir = std::env::temp_dir().join(format!("oortery-edit-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let conf = dir.join("rclone.conf");
    std::fs::write(
        &conf,
        "[p]\ntype = protondrive\nusername = me\napp_version = macos-drive@1.0.0-alpha.1\nmailbox_password = keepme\n",
    )
    .unwrap();
    // The only process-wide state this test binary touches; one test, so no race.
    std::env::set_var("RCLONE_CONFIG", &conf);

    // A 32-char base32 value: exactly the shape rclone mistakes for an already-obscured string.
    let generated = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    esp_core::update_remote(
        "p",
        &[
            f("password", generated, true, true, ""),
            f("app_version", "", false, false, "macos-drive@1.0.0-alpha.1"),
            f("mailbox_password", "", true, true, ""),
            f("username", "me", false, false, "me"),
        ],
    )
    .unwrap();

    let pw = stored(&conf, "password").expect("password saved");
    assert_ne!(pw, generated, "must not be stored as typed");
    assert_eq!(
        reveal(&pw),
        generated,
        "must round-trip through rclone reveal"
    );
    assert_eq!(stored(&conf, "app_version").as_deref(), Some(""), "cleared");
    assert_eq!(
        stored(&conf, "mailbox_password").as_deref(),
        Some("keepme"),
        "blank secret kept"
    );
    assert_eq!(stored(&conf, "username").as_deref(), Some("me"));
    let _ = std::fs::remove_dir_all(&dir);
}
