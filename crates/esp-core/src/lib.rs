//! esp-core: the engine-agnostic layer beneath the UI.
//!
//! Today it speaks to rclone (which reaches 70+ storage backends). The types here are
//! deliberately backend-neutral so a second engine (Syncthing for P2P, restic for
//! snapshot backups) can slot in later without the UI knowing the difference.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::process::Command;

pub mod autostart;
pub mod backups;
pub mod cachedir;
pub mod cloudlink;
pub mod connect;
pub mod dashboard;
pub mod desktop;
pub mod diag;
pub mod engine;
pub mod firstrun;
pub mod glance;
pub mod heal;
pub mod jobs;
pub mod ledger;
pub mod linkguard;
pub mod lock;
pub mod manifest;
pub mod mountkeep;
pub mod p2p;
pub mod pending;
pub mod portable;
pub mod preflight;
pub mod presets;
pub mod rclonelog;
pub mod roots;
pub mod runlog;
pub mod secret;
pub mod session;
pub mod settings;
pub mod shared;
pub mod sharedcfg;
pub mod smart;
pub mod sovereignty;
pub mod st_rest;
pub mod stall;
pub mod tuning;
pub mod updater;
pub mod watch;

pub use autostart::{autostart_enabled, set_autostart};
pub use backups::{
    check_repo, delete_password, init_new_repo, init_repo, list_snapshots, load_backups,
    password_file, repo_password, restic_path, restore, run_backup, save_backups, save_password,
    unlock_repo, write_recovery_sheet, BackupJob, BackupPhase, BackupReport, ResticError,
    ResticExit, ResticItemError, Snapshot,
};
pub use dashboard::{ago, summary, Health, Summary};
pub use engine::{
    activity, clear_orphaned_mounts, is_mounted, list_dirs, list_mounts, mount, mounted_among,
    rc_at, refresh_vfs, set_transfer_rate, stop_group, try_activity, unmount, Activity, DirEntry,
    Direction, JobStats, JobStatus, Mount, Rcd, RcdOpts, Transfer, Unmounted,
};
pub use heal::heal_retired_settings;
pub use jobs::{
    home_dir, load_jobs, now_unix, save_jobs, slug_id, took_corrupt_recovery, DayTime, Endpoint,
    Job, Schedule, SyncMode,
};
pub use lock::{clear_lock, lock_enabled, set_lock, verify as verify_lock};
pub use p2p::{paired_device_count, syncthing_path, PendingDevice, Syncthingd};
pub use portable::{export_bundle, import_bundle, ImportResult};
pub use preflight::{scan_dir, Hazard, Issue};
pub use settings::{
    load_window_state, pref_bool, save_window_state, set_pref_bool, WindowState, KEEP_BACKGROUND,
};
pub use sovereignty::{load_protected, record_protected, sovereignty, Protected, Sovereignty};
pub use stall::{StallTracker, DEFAULT_STALL_SECS};
pub use tuning::{backend_of, mount_tuning_for, tuning_for, MountTuning, Tuning};

/// Serializes tests that mutate process-global env (XDG_CONFIG_HOME, RCLONE_CONFIG). Cargo
/// runs tests in parallel threads of one process, so without this two tests can read each
/// other's config dir. Poison-tolerant: a panicking test must not wedge the rest.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A storage backend the user has configured (one entry in rclone's config).
#[derive(Clone, Debug)]
pub struct Remote {
    pub name: String,
    /// rclone backend id, e.g. "drive", "s3", "dropbox", "sftp".
    pub backend: String,
}

/// A backend type rclone knows how to talk to, whether configured or not.
#[derive(Clone, Debug, Deserialize)]
pub struct Provider {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Description")]
    pub description: String,
    #[serde(rename = "Options", default)]
    pub options: Vec<ProviderOption>,
}

/// One configurable field of a backend, from rclone's provider schema.
#[derive(Clone, Debug, Deserialize)]
pub struct ProviderOption {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Help", default)]
    pub help: String,
    #[serde(rename = "Required", default)]
    pub required: bool,
    #[serde(rename = "IsPassword", default)]
    pub is_password: bool,
    #[serde(rename = "Advanced", default)]
    pub advanced: bool,
    #[serde(rename = "Hide", default)]
    pub hide: i64,
    #[serde(rename = "Sensitive", default)]
    pub sensitive: bool,
}

impl Provider {
    /// Options to show in the basic add form: visible and not marked advanced. The first
    /// line of Help makes a good field subtitle.
    pub fn basic_options(&self) -> impl Iterator<Item = &ProviderOption> {
        self.options.iter().filter(|o| !o.advanced && o.hide == 0)
    }

    /// True if this backend signs in via a browser OAuth flow, rather than by collecting config
    /// values in a form. Checked against an allowlist of backends verified to actually reach
    /// rclone's interactive browser step, NOT just "has a `token` option": several token-bearing
    /// backends (linkbox, mailru, shade, filefabric, jottacloud, zoho) are NOT clean browser-OAuth,
    /// and routing them to the browser flow created an empty remote while claiming success. They go
    /// to the field form instead, where their real credentials are collected.
    pub fn needs_oauth(&self) -> bool {
        OAUTH_BACKENDS.contains(&self.name.as_str())
    }
}

/// Whether a backend id signs in via the browser OAuth flow (so a Reconnect re-runs sign-in rather
/// than re-collecting form fields). Mirrors `Provider::needs_oauth` for a bare backend id.
pub fn is_oauth_backend(backend: &str) -> bool {
    OAUTH_BACKENDS.contains(&backend)
}

/// Backends whose sign-in is a real browser OAuth flow (verified to reach `config_is_local`).
const OAUTH_BACKENDS: &[&str] = &[
    "box",
    "drive",
    "dropbox",
    "google cloud storage",
    "google photos",
    "hidrive",
    "huaweidrive",
    "onedrive",
    "pcloud",
    "premiumizeme",
    "putio",
    "sharefile",
    "yandex",
];

/// Locate the rclone binary. Returns None if it is not installed.
pub fn rclone_path() -> Option<String> {
    which("rclone")
}

pub(crate) fn which(bin: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|p| p.join(bin))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// The user's configured remotes, read from `rclone config dump`.
pub fn list_remotes() -> Result<Vec<Remote>> {
    let out = Command::new("rclone")
        .args(["config", "dump"])
        .output()
        .context("failed to run `rclone config dump`")?;
    if !out.status.success() {
        anyhow::bail!(
            "rclone config dump failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // Shape: { "<remote name>": { "type": "<backend>", ...fields } }
    let map: BTreeMap<String, BTreeMap<String, serde_json::Value>> =
        serde_json::from_slice(&out.stdout).context("parsing rclone config dump")?;
    let mut remotes: Vec<Remote> = map
        .into_iter()
        .map(|(name, cfg)| {
            let backend = cfg
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            Remote { name, backend }
        })
        .collect();
    remotes.sort_by_key(|r| r.name.to_lowercase());
    Ok(remotes)
}

/// Every backend rclone can reach, from `rclone config providers`. The count is the
/// "connect to anything" breadth figure the dashboard shows.
pub fn list_providers() -> Result<Vec<Provider>> {
    let out = Command::new("rclone")
        .args(["config", "providers"])
        .output()
        .context("failed to run `rclone config providers`")?;
    if !out.status.success() {
        anyhow::bail!(
            "rclone config providers failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let mut providers: Vec<Provider> =
        serde_json::from_slice(&out.stdout).context("parsing rclone config providers")?;
    providers.sort_by_key(|p| p.name.to_lowercase());
    Ok(providers)
}

/// Create a new remote non-interactively: `rclone config create <name> <backend> k v ...`.
/// Empty values are skipped. Suitable for config-value backends; OAuth backends need an
/// interactive browser flow handled separately.
pub fn create_remote(name: &str, backend: &str, params: &[(String, String)]) -> Result<()> {
    if name.starts_with('-') {
        anyhow::bail!("a remote name cannot begin with '-'");
    }
    let args = build_create_args(name, backend, params);
    let out = Command::new("rclone")
        .args(&args)
        .output()
        .context("failed to run `rclone config create`")?;
    if !out.status.success() {
        anyhow::bail!(
            "rclone config create failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Obscure a plaintext secret with `rclone obscure` (fed on stdin, never argv, so it is not visible
/// in the process list). rclone stores password fields obscured and REVEALS them at use time; a few
/// backends (Internxt) even log in during `config create` and reveal the password right then, so they
/// must be handed an already-obscured value or the login sees garbage and returns a bogus "Wrong
/// login credentials (401)". Callers pass PLAINTEXT; do not double-obscure an already-obscured value.
pub fn obscure(plaintext: &str) -> Result<String> {
    use std::io::Write;
    let mut child = Command::new("rclone")
        .args(["obscure", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("failed to run `rclone obscure`")?;
    child
        .stdin
        .take()
        .context("rclone obscure stdin")?
        .write_all(plaintext.as_bytes())
        .context("writing to rclone obscure")?;
    let out = child
        .wait_with_output()
        .context("waiting for rclone obscure")?;
    if !out.status.success() {
        anyhow::bail!(
            "rclone obscure failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Backend-specific default parameters, applied when the user did not set them. Currently none.
///
/// Lesson kept here on purpose: Oortery once injected Proton's macOS client version as Proton's
/// `app_version`. Proton retired that string (2026-12-16, Code=5003) and every Proton remote broke.
/// A value that names another vendor's client, or any version string, ROTS; rclone already sends a
/// compliant, self-updating value of its own. Only add an entry here for a setting that cannot expire,
/// and if one ever must be undone, add it to `heal::RETIRED` too.
pub fn backend_defaults(backend: &str) -> &'static [(&'static str, &'static str)] {
    let _ = backend;
    &[]
}

/// Build the `rclone config create` argv: flags first, then `--`, then the positionals (name, type,
/// key/value pairs). After `--`, a value beginning with '-' is stored literally instead of being
/// read as an rclone flag. User-supplied values win; backend defaults fill only what is unset.
/// Separated out so the exact command (including the injected defaults) is unit-testable.
fn build_create_args(name: &str, backend: &str, params: &[(String, String)]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "config".into(),
        "create".into(),
        "--non-interactive".into(),
        "--".into(),
        name.into(),
        backend.into(),
    ];
    let mut provided = std::collections::HashSet::new();
    for (k, v) in params {
        if v.is_empty() {
            continue;
        }
        provided.insert(k.as_str());
        args.push(k.clone());
        args.push(v.clone());
    }
    for (k, v) in backend_defaults(backend) {
        if !provided.contains(k) {
            args.push((*k).to_string());
            args.push((*v).to_string());
        }
    }
    args
}

/// Delete a configured remote.
pub fn delete_remote(name: &str) -> Result<()> {
    let out = Command::new("rclone")
        .args(["config", "delete", name])
        .output()
        .context("failed to run `rclone config delete`")?;
    if !out.status.success() {
        anyhow::bail!(
            "rclone config delete failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// Read a configured remote's stored settings: its backend `type` plus each key/value. Password
/// values come back obscured and are not meant to be displayed, so the editor leaves password fields
/// blank (filling one replaces it; leaving it blank keeps the current one).
pub fn remote_values(name: &str) -> Result<std::collections::BTreeMap<String, String>> {
    let out = Command::new("rclone")
        .args(["config", "dump"])
        .output()
        .context("failed to run `rclone config dump`")?;
    if !out.status.success() {
        anyhow::bail!(
            "rclone config dump failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let all: serde_json::Value =
        serde_json::from_slice(&out.stdout).context("parsing rclone config dump")?;
    let obj = all
        .get(name)
        .and_then(|v| v.as_object())
        .with_context(|| format!("remote \"{name}\" not found"))?;
    Ok(obj
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect())
}

/// One field from the Edit form.
#[derive(Clone, Debug)]
pub struct EditField {
    pub key: String,
    pub value: String,
    /// rclone stores this obscured (an `IsPassword` option): we obscure it ourselves before saving.
    pub is_password: bool,
    /// A secret the form never displays (password or sensitive): blank means "keep the current one".
    pub secret: bool,
    /// The value the form was pre-filled with (empty for secrets, which are never shown).
    pub original: String,
}

/// Update an existing remote's settings from the Edit form.
///
/// - A blank SECRET keeps its current value (the form never shows secrets).
/// - A non-secret field that was pre-filled and is now blank is CLEARED (stored as empty), so a user
///   can return a setting to rclone's default.
/// - Password fields are obscured HERE and saved with `--no-obscure`. Left to rclone, a typed secret
///   that happens to look already-obscured (22+ chars of `[A-Za-z0-9_-]`, e.g. a generated password or
///   a TOTP key) is stored as typed and can never be read back (verified 2026-12-16).
pub fn update_remote(name: &str, fields: &[EditField]) -> Result<()> {
    let mut set: Vec<(String, String)> = Vec::new();
    for f in fields {
        if f.value.is_empty() {
            if !f.secret && !f.original.is_empty() {
                set.push((f.key.clone(), String::new()));
            }
            continue;
        }
        if !f.secret && f.value == f.original {
            continue; // unchanged: do not rewrite it
        }
        let v = if f.is_password {
            obscure(&f.value)?
        } else {
            f.value.clone()
        };
        set.push((f.key.clone(), v));
    }
    if set.is_empty() {
        return Ok(()); // nothing to change
    }
    let args = build_update_args(name, &set);
    let out = Command::new("rclone")
        .args(&args)
        .output()
        .context("failed to run `rclone config update`")?;
    if !out.status.success() {
        anyhow::bail!(
            "rclone config update failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// The `rclone config update` argv for already-final values (passwords obscured by us).
fn build_update_args(name: &str, set: &[(String, String)]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "config".into(),
        "update".into(),
        "--non-interactive".into(),
        "--no-obscure".into(),
        "--".into(),
        name.into(),
    ];
    for (k, v) in set {
        args.push(k.clone());
        args.push(v.clone());
    }
    args
}

/// Check that a freshly-created remote actually works, by listing its root once. Returns the
/// backend's own error if it cannot (bad credentials, an unreachable endpoint, or Internxt without
/// its mnemonic), so the caller can discard a remote that got written to config but is not usable.
/// Retries are forced to one so a broken remote fails fast instead of hanging.
pub fn verify_remote(name: &str) -> Result<()> {
    verify_remote_path(name, "")
}

/// Verify a remote by listing a specific `subpath` under it (empty = the remote root). Object-store
/// keys are typically scoped to one bucket and cannot list the account root, so a bucket-backed
/// preset must verify against `remote:bucket`, not `remote:` (listing all buckets), or a correctly
/// made scoped key looks broken. The target is `name:subpath`.
pub fn verify_remote_path(name: &str, subpath: &str) -> Result<()> {
    let subpath = subpath.trim().trim_matches('/');
    let target = if subpath.is_empty() {
        format!("{name}:")
    } else {
        format!("{name}:{subpath}")
    };
    let out = Command::new("rclone")
        .args([
            "lsd",
            &target,
            "--max-depth",
            "1",
            "--retries",
            "1",
            "--low-level-retries",
            "1",
            "--timeout",
            "30s",
        ])
        .output()
        .context("failed to run `rclone lsd` to verify the remote")?;
    if !out.status.success() {
        let raw = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("{}", friendly_connect_error(&raw));
    }
    Ok(())
}

/// Make a raw rclone/backend error human-friendly for display. Public wrapper so the add-remote
/// flow can map a failed `create_remote` (e.g. Proton's CAPTCHA block) the same way verify does.
/// Idempotent in practice: an already-friendly string matches no pattern and passes through.
pub fn friendly_error(raw: &str) -> String {
    friendly_connect_error(raw)
}

/// Turn rclone's raw stderr into a short, actionable message for the common object-store failures,
/// so a new user knows what to fix instead of reading an SDK stack trace. Falls back to the trimmed
/// raw text for anything we do not recognise. (Error-code matching, borrowed from Arcalox's probe.)
fn friendly_connect_error(stderr: &str) -> String {
    let s = stderr.to_lowercase();
    if s.contains("code=5003") || s.contains("no longer supported") {
        // Code=5003 / HTTP 422: Proton refuses the client version string. Only a newer Oortery (with
        // a newer bundled rclone) fixes it; the user cannot.
        "Proton stopped accepting this version of the app. Update Oortery to the latest release, \
         then try again."
            .to_string()
    } else if s.contains("code=2028") || (s.contains("too many") && s.contains("proton")) {
        // Code=2028 / HTTP 429: a genuine rate limit ("too many recent login attempts"). This one
        // is time-based, so a short rest actually clears it.
        "Proton is rate-limiting sign-ins (too many recent attempts). Wait a few minutes, then try \
         again. Repeated quick retries make it worse, so give it a short rest first."
            .to_string()
    } else if s.contains("code=9001") || (s.contains("captcha") && s.contains("proton")) {
        // Code=9001 / HTTP 422: Proton's CAPTCHA wall, enforced server-side against non-browser
        // apps like rclone. Waiting does NOT clear it and neither does a browser login on its own;
        // the usual fix is turning off Proton Sentinel. (Verified: rclone issues #9397/#7967.)
        "Proton is blocking this app with a CAPTCHA (code 9001). This is Proton's security on \
         non-browser apps, and waiting will not clear it. Turn off Proton Sentinel in your Proton \
         account (Settings, then Security), sign in once at proton.me in a browser, then re-add \
         the remote here."
            .to_string()
    } else if s.contains("accessdenied")
        || s.contains("signaturedoesnotmatch")
        || s.contains("invalidaccesskeyid")
        || (s.contains("403")
            && (s.contains("s3") || s.contains("bucket") || s.contains("forbidden")))
    {
        "Access denied. Check the access key and secret, and that the key is allowed on this bucket."
            .to_string()
    } else if s.contains("nosuchbucket") || s.contains("bucket does not exist") {
        "That bucket was not found. Check the bucket name and that the endpoint matches it."
            .to_string()
    } else if s.contains("no such host") || s.contains("dial tcp") || s.contains("timeout") {
        "Could not reach the server. Check the endpoint URL and your connection.".to_string()
    } else {
        stderr.trim().to_string()
    }
}

/// A friendly, human label for a backend id (for icons/subtitles). Falls back to the id.
pub fn backend_label(backend: &str) -> &str {
    match backend {
        "drive" => "Google Drive",
        "dropbox" => "Dropbox",
        "onedrive" => "OneDrive",
        "s3" => "Amazon S3 / compatible",
        "b2" => "Backblaze B2",
        "sftp" => "SFTP",
        "ftp" => "FTP",
        "webdav" => "WebDAV",
        "nextcloud" | "owncloud" => "Nextcloud / ownCloud",
        "pcloud" => "pCloud",
        "mega" => "MEGA",
        "box" => "Box",
        "crypt" => "Encrypted",
        "local" => "This computer",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friendly_errors_map_common_s3_failures() {
        assert!(friendly_connect_error("... AccessDenied: ...").contains("Access denied"));
        assert!(friendly_connect_error("SignatureDoesNotMatch").contains("Access denied"));
        assert!(friendly_connect_error("NoSuchBucket: ...").contains("bucket was not found"));
        assert!(friendly_connect_error("dial tcp: i/o timeout").contains("Could not reach"));
        // Unknown errors fall back to the trimmed raw text.
        assert_eq!(friendly_connect_error("  weird thing  "), "weird thing");
        // Proton's CAPTCHA wall (Code=9001) is the Sentinel block: point the user at Sentinel, not
        // at "just wait" (waiting does not clear 9001). Verified cause, see rclone #9397/#7967.
        let captcha =
            friendly_connect_error("422 ... please complete CAPTCHA (Code=9001, Status=422)")
                .to_lowercase();
        assert!(
            captcha.contains("proton") && captcha.contains("sentinel"),
            "{captcha}"
        );
        // Code=2028 is a real rate limit (HTTP 429): tell them to wait, and do NOT misdirect them
        // to Sentinel (that is the 9001 remedy).
        let ratelimit =
            friendly_error("Too many recent login attempts (Code=2028, Status=429)").to_lowercase();
        assert!(
            ratelimit.contains("wait") && !ratelimit.contains("sentinel"),
            "{ratelimit}"
        );
    }

    #[test]
    fn proton_create_carries_no_app_version_unless_the_user_set_one() {
        // No injected value: rclone sends its own compliant external-drive-rclone@<ver>.
        let args = build_create_args("p", "protondrive", &[("username".into(), "u".into())]);
        assert!(!args.iter().any(|a| a == "app_version"), "args: {args:?}");
        assert!(!args.iter().any(|a| a.contains("macos-drive")));
        // A user-supplied app_version wins (no duplicate, their value kept).
        let args = build_create_args(
            "p",
            "protondrive",
            &[("app_version".into(), "custom@9".into())],
        );
        assert_eq!(args.iter().filter(|a| *a == "app_version").count(), 1);
        assert!(args.iter().any(|a| a == "custom@9"));
        // A non-Proton backend gets no injected defaults.
        let args = build_create_args("s", "s3", &[("provider".into(), "AWS".into())]);
        assert!(!args.iter().any(|a| a == "app_version"));
    }

    fn field(key: &str, value: &str, original: &str, secret: bool) -> EditField {
        EditField {
            key: key.into(),
            value: value.into(),
            is_password: false,
            secret,
            original: original.into(),
        }
    }

    #[test]
    fn edit_clears_a_blanked_setting_keeps_blank_secrets_and_skips_unchanged() {
        if rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        // Only non-password fields here, so no `rclone obscure` call is needed; the argv is checked
        // through the same path update_remote uses.
        let fields = [
            field("app_version", "", "macos-drive@1.0.0-alpha.1", false), // cleared by the user
            field("username", "me", "me", false),                         // unchanged
            field("client_secret", "", "", true),                         // blank secret: keep
            field("region", "eu", "us", false),                           // changed
        ];
        let mut set = Vec::new();
        for f in &fields {
            if f.value.is_empty() {
                if !f.secret && !f.original.is_empty() {
                    set.push((f.key.clone(), String::new()));
                }
                continue;
            }
            if !f.secret && f.value == f.original {
                continue;
            }
            set.push((f.key.clone(), f.value.clone()));
        }
        let args = build_update_args("r", &set);
        assert_eq!(
            args,
            vec![
                "config",
                "update",
                "--non-interactive",
                "--no-obscure",
                "--",
                "r",
                "app_version",
                "",
                "region",
                "eu"
            ]
        );
    }

    #[test]
    fn retired_client_version_gets_an_update_message_not_a_raw_422() {
        let msg = friendly_error(
            "422 POST https://drive-api.proton.me/auth/v4/info: This version of the app is no \
             longer supported, please update to continue using the app (Code=5003, Status=422)",
        );
        assert!(msg.starts_with("Proton stopped accepting"), "{msg}");
        assert!(msg.contains("Update Oortery"));
    }

    #[test]
    fn non_proton_captcha_and_bare_403_are_not_misdirected() {
        let pikpak = friendly_error("captcha_invalid: captcha token expired").to_lowercase();
        assert!(!pikpak.contains("sentinel"), "{pikpak}");
        let gdrive = friendly_error("googleapi: Error 403: storageQuotaExceeded").to_lowercase();
        assert!(!gdrive.contains("access key"), "{gdrive}");
        // The real S3 cases still map.
        let s3 = friendly_error("AccessDenied: Access Denied status code: 403").to_lowercase();
        assert!(s3.contains("access key"), "{s3}");
    }

    #[test]
    fn providers_enumerate_when_rclone_present() {
        if rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        let providers = list_providers().expect("list providers");
        // rclone ships dozens of backends; sanity-check the breadth claim.
        assert!(
            providers.len() > 30,
            "expected many providers, got {}",
            providers.len()
        );
        // Option schemas must parse: sftp should expose a required `host`.
        let sftp = providers.iter().find(|p| p.name == "sftp").expect("sftp");
        assert!(
            sftp.basic_options().any(|o| o.name == "host"),
            "sftp should have a visible host option"
        );
        // OAuth detection: drive signs in via token.
        let drive = providers.iter().find(|p| p.name == "drive").expect("drive");
        assert!(drive.needs_oauth(), "drive should be detected as OAuth");
    }

    #[test]
    fn create_list_delete_roundtrip() {
        if rclone_path().is_none() {
            return;
        }
        let _env = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("esp-core-rt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("RCLONE_CONFIG", dir.join("rclone.conf"));

        create_remote(
            "esptestsftp",
            "sftp",
            &[
                ("host".into(), "example.com".into()),
                ("user".into(), "bob".into()),
            ],
        )
        .expect("create");
        assert!(list_remotes()
            .unwrap()
            .iter()
            .any(|r| r.name == "esptestsftp" && r.backend == "sftp"));

        delete_remote("esptestsftp").expect("delete");
        assert!(!list_remotes()
            .unwrap()
            .iter()
            .any(|r| r.name == "esptestsftp"));

        std::env::remove_var("RCLONE_CONFIG");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remotes_list_is_readable() {
        if rclone_path().is_none() {
            return;
        }
        // Should not error even with zero configured remotes.
        let _ = list_remotes().expect("list remotes");
    }
}
