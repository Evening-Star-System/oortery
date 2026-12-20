//! Backups via restic: versioned, encrypted, deduplicated snapshots. A second engine behind
//! the same engine-neutral surface the UI already trusts. The repo can be local or, via
//! `rclone:remote:path`, any connected cloud, so backups compose with the rclone rail.
//!
//! The repo password lives in a 0600 file under the config dir (restic `--password-file`).
//! TODO: move it to the OS keyring (secret-service) before real use; a plaintext file is an
//! alpha stopgap, not the ethos-correct home for a secret.

use crate::jobs::{config_dir, Endpoint, Schedule};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A saved backup: what to protect, and where the (encrypted) repo lives.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackupJob {
    pub id: String,
    pub name: String,
    /// Local folders to back up.
    pub sources: Vec<String>,
    /// Where the restic repository lives (local path, or a cloud via rclone).
    pub repo: Endpoint,
    /// restic exclude patterns (e.g. "node_modules", "*.tmp", ".git"). Skips matching files
    /// so a huge build tree does not bloat the repo or stall a touchy backend. `default` keeps
    /// older stored jobs (without the field) loadable.
    #[serde(default)]
    pub excludes: Vec<String>,
    /// How often to back up on its own.
    #[serde(default)]
    pub schedule: Schedule,
    /// Unix seconds of the last run, for scheduling.
    #[serde(default)]
    pub last_run: Option<i64>,
    /// A pinned time of day for Daily/Weekly schedules. `None` keeps the plain interval behaviour.
    #[serde(default)]
    pub at: Option<crate::jobs::DayTime>,
    /// How many snapshots to keep (restic `forget --keep-*`, then prune). `None` keeps everything,
    /// as before; Shared folders use `Retention::standard()`.
    #[serde(default)]
    pub retention: Option<Retention>,
}

/// restic's own retention policy (https://restic.readthedocs.io/en/stable/060_forget.html).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Retention {
    pub keep_daily: u32,
    pub keep_weekly: u32,
}

impl Retention {
    /// 30 daily, then 52 weekly (design step 7).
    pub fn standard() -> Retention {
        Retention {
            keep_daily: 30,
            keep_weekly: 52,
        }
    }

    pub fn args(&self) -> Vec<String> {
        vec![
            "--keep-daily".into(),
            self.keep_daily.to_string(),
            "--keep-weekly".into(),
            self.keep_weekly.to_string(),
            "--prune".into(),
        ]
    }
}

/// Apply a job's retention: `restic forget --keep-daily N --keep-weekly M --prune`. A job without
/// retention is left untouched.
pub fn apply_retention(job: &BackupJob) -> Result<()> {
    let Some(r) = &job.retention else {
        return Ok(());
    };
    let out = restic_cmd(job)?
        .arg("forget")
        .args(r.args())
        .args(retry_lock_args(restic_version()))
        .output()
        .context("running restic forget")?;
    let stderr = parse_restic_stderr(&String::from_utf8_lossy(&out.stderr));
    let exit = ResticExit::from_status(out.status).refined(&stderr);
    if exit != ResticExit::Ok {
        return Err(ResticError {
            exit,
            message: failure_message(exit, &stderr, "forget"),
        }
        .into());
    }
    Ok(())
}

/// One restic snapshot.
#[derive(Clone, Debug, Deserialize)]
pub struct Snapshot {
    pub id: String,
    pub short_id: String,
    pub time: String,
    #[serde(default)]
    pub paths: Vec<String>,
}

/// Locate the restic binary. None if it is not installed.
pub fn restic_path() -> Option<String> {
    crate::which("restic")
}

/// Path to the backups store: `<config dir>/backups.json`.
pub fn backups_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("backups.json"))
}

/// Load saved backup jobs. An absent store is an empty list; a corrupt one is set aside, not lost.
pub fn load_backups() -> Result<Vec<BackupJob>> {
    crate::jobs::load_store(&backups_path()?)
}

/// Save the whole set of backup jobs atomically.
pub fn save_backups(jobs: &[BackupJob]) -> Result<()> {
    let path = backups_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(jobs).context("serializing backups")?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// The 0600 password file for a job's repo.
pub fn password_file(id: &str) -> Result<PathBuf> {
    Ok(config_dir()?.join(format!("backup-{id}.pw")))
}

/// Write a human-readable recovery sheet (backup name, where it is stored, and the password) to the
/// user's Downloads folder, so a zero-knowledge backup has a durable, offline record the way a seed
/// phrase does. Deliberately writes the secret in plaintext: it is a record the user chooses to keep.
/// Returns the file path. The password itself is never logged.
pub fn write_recovery_sheet(name: &str, repo: &str, key: &str) -> Result<PathBuf> {
    let dir = downloads_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let safe: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect();
    let safe = if safe.trim_matches('-').is_empty() {
        "backup".to_string()
    } else {
        safe
    };
    let body = format!(
        "Oortery backup recovery sheet\n\
         ------------------------------\n\n\
         Backup:   {name}\n\
         Stored:   {repo}\n\
         Password: {key}\n\n\
         Keep this somewhere safe and private. This password encrypts the backup.\n\
         Without it the backup can never be read, and there is no reset or recovery.\n"
    );
    create_new_secret_file(
        &dir,
        &format!("Oortery-Recovery-{safe}"),
        "txt",
        body.as_bytes(),
    )
}

/// Create a brand-new private file in `dir` named `{stem}.{ext}`, or `{stem} (2).{ext}`,
/// `{stem} (3).{ext}` and so on when that name is taken. Never replaces an existing file: the open
/// uses `create_new`, which is atomic on the final name, and the file is born 0600 (there is no
/// moment where it exists with wider permissions). Written and fsynced before its path is returned.
fn create_new_secret_file(dir: &Path, stem: &str, ext: &str, bytes: &[u8]) -> Result<PathBuf> {
    for n in 1..=999u32 {
        let name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let path = dir.join(name);
        let mut file = match private_new_file(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        };
        if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            // Only the half-written file this call created a moment ago is removed.
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(e).with_context(|| format!("writing {}", path.display()));
        }
        return Ok(path);
    }
    bail!("too many files named {stem} in {}", dir.display())
}

/// Open `path` as a new file (failing if it already exists) that only this user can read and write.
fn private_new_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Replace `path` with a private (0600) file holding what `fill` writes. A new temp file in the same
/// directory (created 0600 with `create_new`) is written and fsynced, renamed over the target, and the
/// directory is fsynced so the rename itself is durable. If anything fails before the rename, the old
/// file is untouched and the temp file is removed.
fn replace_secret_file<F>(path: &Path, fill: F) -> Result<()>
where
    F: FnOnce(&mut std::fs::File) -> std::io::Result<()>,
{
    let dir = path
        .parent()
        .context("a secret file needs a parent directory")?;
    std::fs::create_dir_all(dir)?;
    let file_name = path
        .file_name()
        .context("a secret file needs a name")?
        .to_string_lossy()
        .into_owned();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{file_name}.{}-{nanos}.tmp", std::process::id()));
    let mut file = private_new_file(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let written = fill(&mut file).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replacing {}", path.display()));
    }
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing {}", dir.display()))?;
    Ok(())
}

/// The user's Downloads folder (`$HOME/Downloads`) if it exists, else `$HOME`, else the temp dir.
fn downloads_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let dl = PathBuf::from(&home).join("Downloads");
        if dl.is_dir() {
            return dl;
        }
        return PathBuf::from(home);
    }
    std::env::temp_dir()
}

/// Store a job's repo password. Prefers the OS keyring; falls back to a 0600 file only where no
/// keyring is available (headless/minimal systems). On a successful keyring store, any stale
/// fallback file is removed so there is one source of truth, not a lingering plaintext copy.
pub fn save_password(id: &str, password: &str) -> Result<()> {
    if crate::secret::keyring_set(id, password) {
        if let Ok(p) = password_file(id) {
            let _ = std::fs::remove_file(p);
        }
        return Ok(());
    }
    write_password_file(id, password)
}

fn write_password_file(id: &str, password: &str) -> Result<()> {
    let path = password_file(id)?;
    replace_secret_file(&path, |f| f.write_all(password.as_bytes()))
}

/// The repo password for `id`: from the OS keyring, else the 0600 fallback file. If it is read from
/// the file and a keyring is now available, it is migrated into the keyring and the plaintext file
/// removed, so an existing on-disk password is upgraded automatically on the next backup.
pub fn repo_password(id: &str) -> Result<String> {
    if let Some(pw) = crate::secret::keyring_get(id) {
        return Ok(pw);
    }
    let path = password_file(id)?;
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("reading the backup password for {id}"))?;
    let pw = raw.trim_end_matches(['\n', '\r']).to_string();
    if crate::secret::keyring_set(id, &pw) {
        let _ = std::fs::remove_file(&path);
    }
    Ok(pw)
}

/// Forget a job's repo password from everywhere (keyring and any fallback file). On backup delete.
pub fn delete_password(id: &str) {
    crate::secret::keyring_delete(id);
    if let Ok(p) = password_file(id) {
        let _ = std::fs::remove_file(p);
    }
}

fn restic_cmd(job: &BackupJob) -> Result<Command> {
    let mut c = Command::new("restic");
    c.arg("--repo").arg(job.repo.restic_repo());
    // The password goes to restic via env, not a file or argv: with the keyring there is no
    // plaintext file at all, and env is only readable by the same user's processes.
    c.env("RESTIC_PASSWORD", repo_password(&job.id)?);
    // When the repo is a cloud remote, restic shells out to rclone, which honors RCLONE_*
    // env. Apply the destination backend's throttle/retry envelope so a cloud backup is as
    // gentle as a sync to the same backend (the Proton many-small-files hang bites restic too;
    // wrapping in restic reduces file count but the pack uploads still face the rate limit).
    for (k, v) in crate::tuning::tuning_for(&crate::tuning::backend_from_config(
        job.repo.remote.as_deref(),
    ))
    .as_rclone_env()
    {
        c.env(k, v);
    }
    Ok(c)
}

/// Initialise the repo. Idempotent: an already-initialised repo is fine.
pub fn init_repo(job: &BackupJob) -> Result<()> {
    let out = restic_cmd(job)?
        .arg("init")
        .output()
        .context("running restic init")?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("already initialized") || err.contains("already exists") {
        return Ok(());
    }
    bail!("restic init failed: {}", err.trim());
}

/// Create a repository that must be new (a Shared folder's snapshots). Unlike `init_repo`, a
/// repository already at that place is refused, never adopted: Oortery's fresh key cannot open
/// it, and a recovery sheet with that key would not open the person's existing snapshots.
pub fn init_new_repo(job: &BackupJob) -> Result<()> {
    let out = restic_cmd(job)?
        .arg("init")
        .output()
        .context("running restic init")?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("already initialized") || err.contains("already exists") {
        bail!(
            "A snapshot store from an earlier setup is already at {}, locked with its own key. \
             Turn daily snapshots off, or remove that store, then start again.",
            job.repo.display()
        );
    }
    bail!("restic init failed: {}", err.trim());
}

/// Remove stale locks from the repo (restic only removes locks whose owning process is
/// gone or long expired, so this is safe to call even if another backup is running). This
/// is the recovery for the documented "repository is already locked" wedge: a backend 429
/// or an interrupted run can leave a lock that blocks every future backup.
pub fn unlock_repo(job: &BackupJob) -> Result<()> {
    let out = restic_cmd(job)?
        .arg("unlock")
        .output()
        .context("running restic unlock")?;
    if !out.status.success() {
        bail!(
            "restic unlock failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// How a restic command ended, from its documented exit codes (restic doc/075_scripting.rst):
/// 0 ok, 1 failed, 2 Go runtime error, 3 backup could not read some source data (the snapshot is
/// still written), 10 repository does not exist (0.17.0+), 11 failed to lock the repository
/// (0.17.0+), 12 wrong password (0.17.1+), 130 interrupted. "If an unknown exit code is returned,
/// then it MUST be treated as a command failure", so anything else is `Failed`. A process killed by
/// a signal has no exit code at all and is `Interrupted`, which never counts as a successful run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResticExit {
    Ok,
    Partial,
    NoRepo,
    Locked,
    WrongPassword,
    Interrupted,
    Failed(i32),
}

impl ResticExit {
    /// Map an exit code (`None` = ended by a signal) to an outcome.
    pub fn from_code(code: Option<i32>) -> Self {
        match code {
            None | Some(130) => ResticExit::Interrupted,
            Some(0) => ResticExit::Ok,
            Some(3) => ResticExit::Partial,
            Some(10) => ResticExit::NoRepo,
            Some(11) => ResticExit::Locked,
            Some(12) => ResticExit::WrongPassword,
            Some(c) => ResticExit::Failed(c),
        }
    }

    /// The outcome of a finished restic process.
    pub fn from_status(status: std::process::ExitStatus) -> Self {
        Self::from_code(status.code())
    }

    /// True when a snapshot was written: a clean run, or a partial one (some source files could not
    /// be read, everything else is in the snapshot). Every other outcome is a failed run.
    pub fn wrote_snapshot(self) -> bool {
        matches!(self, ResticExit::Ok | ResticExit::Partial)
    }

    /// Refine a plain failure (exit 1) using restic's wording, for restic older than 0.17, which
    /// returns 1 for a wrong password, a missing repository and a lock alike. Only used when restic
    /// sent no `exit_error` message: a restic new enough to send one also sends the specific code, so
    /// its exit 1 really is a general failure.
    fn refined(self, stderr: &ResticStderr) -> Self {
        if self != ResticExit::Failed(1) || stderr.exit_message.is_some() {
            return self;
        }
        let text = stderr.text.to_lowercase();
        if text.contains("wrong password") {
            ResticExit::WrongPassword
        } else if is_lock_error(&text) {
            ResticExit::Locked
        } else if text.contains("repository does not exist")
            || text.contains("is there a repository at the following location")
        {
            ResticExit::NoRepo
        } else {
            self
        }
    }
}

/// One file or folder restic reported it could not process (an `error` message on stderr).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResticItemError {
    /// The path restic was working on (`item`).
    pub item: String,
    /// restic's message for it (`error.message`), when present. restic 0.16 sends the Go error as
    /// an object without a message, so this can be empty.
    pub message: Option<String>,
}

/// What restic said on stderr: per-item errors and its final `exit_error` message (both JSON with
/// `--json`, restic doc/075_scripting.rst), plus every line that was not JSON (older restic, or a
/// command run without `--json`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResticStderr {
    pub items: Vec<ResticItemError>,
    pub exit_message: Option<String>,
    pub text: String,
}

/// Parse restic's stderr line by line. A line is JSON when it parses as an object with a
/// `message_type`; anything else is kept as plain text.
pub fn parse_restic_stderr(stderr: &str) -> ResticStderr {
    let mut out = ResticStderr::default();
    let mut text = Vec::new();
    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = serde_json::from_str::<serde_json::Value>(trimmed).ok();
        let kind = parsed
            .as_ref()
            .and_then(|v| v.get("message_type"))
            .and_then(|m| m.as_str())
            .map(str::to_string);
        match (parsed, kind.as_deref()) {
            (Some(v), Some("error")) => {
                let item = v
                    .get("item")
                    .and_then(|i| i.as_str())
                    .unwrap_or_default()
                    .to_string();
                let message = v
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .filter(|m| !m.is_empty())
                    .map(str::to_string);
                out.items.push(ResticItemError { item, message });
            }
            (Some(v), Some("exit_error")) => {
                out.exit_message = v
                    .get("message")
                    .and_then(|m| m.as_str())
                    .map(|m| m.trim().to_string());
            }
            (Some(_), Some(_)) => {}
            _ => text.push(trimmed.to_string()),
        }
    }
    out.text = text.join("\n");
    out
}

/// The most useful wording restic gave: its `exit_error` message, else its plain text, else the
/// item errors.
fn restic_said(stderr: &ResticStderr) -> String {
    if let Some(m) = &stderr.exit_message {
        return m.clone();
    }
    if !stderr.text.trim().is_empty() {
        return stderr.text.trim().to_string();
    }
    stderr
        .items
        .iter()
        .map(|e| match &e.message {
            Some(m) => format!("{}: {m}", e.item),
            None => e.item.clone(),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// A plain sentence for a failed restic command. `what` names the step ("backup", "check").
fn failure_message(exit: ResticExit, stderr: &ResticStderr, what: &str) -> String {
    match exit {
        ResticExit::WrongPassword => "The backup password was not accepted. This backup's \
             repository was made with a different password; use the one on its recovery sheet."
            .to_string(),
        ResticExit::NoRepo => "No backup repository was found where this backup is stored. \
             If the drive or cloud folder moved, edit the backup to point at it."
            .to_string(),
        ResticExit::Locked => "The backup repository is locked by another backup that is still \
             running. Try again when it has finished."
            .to_string(),
        ResticExit::Interrupted => {
            format!("The {what} was interrupted before it finished; nothing was marked as done.")
        }
        ResticExit::Failed(code) => {
            let said = restic_said(stderr);
            if said.is_empty() {
                format!("restic {what} failed (exit code {code})")
            } else {
                format!("restic {what} failed: {said}")
            }
        }
        ResticExit::Ok | ResticExit::Partial => format!("restic {what} finished"),
    }
}

/// A failed restic command, carrying its classified outcome so the caller can react to it (a lock
/// is cleared and retried once) without matching on wording.
#[derive(Debug)]
pub struct ResticError {
    pub exit: ResticExit,
    pub message: String,
}

impl std::fmt::Display for ResticError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ResticError {}

/// Parse `restic version` output ("restic 0.16.4 compiled with go1.22.2 on linux/amd64").
fn parse_restic_version(out: &str) -> Option<(u32, u32, u32)> {
    let v = out.split_whitespace().nth(1)?;
    let mut parts = v.split(['.', '-']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

/// The version of the restic on PATH, if it answers.
pub fn restic_version() -> Option<(u32, u32, u32)> {
    let out = Command::new("restic").arg("version").output().ok()?;
    parse_restic_version(&String::from_utf8_lossy(&out.stdout))
}

/// `--retry-lock` exists from restic 0.16.0: wait up to a minute for another process's lock to go
/// before giving up. An older (or unreadable) version gets no flag.
fn retry_lock_args(version: Option<(u32, u32, u32)>) -> &'static [&'static str] {
    match version {
        Some(v) if v >= (0, 16, 0) => &["--retry-lock", "1m"],
        _ => &[],
    }
}

/// Structural integrity check: verifies the repo's index, trees, and that every referenced
/// pack blob exists. Catches the restic-over-rclone corruption class (a snapshot pointing at
/// a missing or partially-uploaded pack) that would otherwise surface only at restore time.
/// Does not download file data, so it is bounded by metadata size, not repo size.
pub fn check_repo(job: &BackupJob) -> Result<()> {
    let out = restic_cmd(job)?
        .arg("check")
        .args(retry_lock_args(restic_version()))
        .output()
        .context("running restic check")?;
    let stderr_raw = String::from_utf8_lossy(&out.stderr).to_string();
    let stderr = parse_restic_stderr(&stderr_raw);
    let exit = ResticExit::from_status(out.status).refined(&stderr);
    match exit {
        ResticExit::Ok => Ok(()),
        ResticExit::WrongPassword
        | ResticExit::NoRepo
        | ResticExit::Locked
        | ResticExit::Interrupted => Err(ResticError {
            exit,
            message: failure_message(exit, &stderr, "check"),
        }
        .into()),
        _ => {
            // restic writes its findings to both streams; surface whatever is there.
            let msg = if stderr_raw.trim().is_empty() {
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            } else {
                stderr_raw.trim().to_string()
            };
            bail!("repository integrity check failed: {msg}");
        }
    }
}

/// True if restic's wording reads as a lock contention (restic older than 0.17 has no exit code
/// for it).
fn is_lock_error(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("already locked") || m.contains("unable to create lock")
}

/// Where a running backup is in its lifecycle. The UI shows this verbatim because the point
/// of ESP is honest state: "verifying" is a real phase, not padding at 100%.
#[derive(Clone, Copy, Debug)]
pub enum BackupPhase {
    /// Uploading data; fraction done in 0.0..1.0.
    Backing(f64),
    /// Data written; verifying repository integrity before the backup counts as done.
    Verifying,
}

/// A backup that was written and verified. `unreadable` lists the source files restic could not
/// read (exit 3, Partial): the snapshot holds everything else, and the run is a warning, not a
/// clean success.
#[derive(Clone, Debug)]
pub struct BackupReport {
    pub snapshot: String,
    pub partial: bool,
    pub unreadable: Vec<ResticItemError>,
    /// Set when the snapshot is safe but applying the job's retention failed (shown, never hidden).
    pub retention_error: Option<String>,
}

/// How many unreadable files the UI lists before saying "and N more"; Diagnostics gets them all.
pub const PARTIAL_UI_LIMIT: usize = 20;

impl BackupReport {
    /// "Backed up, but 3 files could not be read" for a partial run, `None` for a clean one.
    pub fn warning(&self) -> Option<String> {
        if !self.partial {
            return self.retention_error.as_ref().map(|_| {
                "Backed up, but old snapshots could not be cleared (see Diagnostics)".to_string()
            });
        }
        let n = self.unreadable.len();
        Some(match n {
            0 => "Backed up, but some files could not be read".to_string(),
            1 => "Backed up, but 1 file could not be read".to_string(),
            n => format!("Backed up, but {n} files could not be read"),
        })
    }

    /// The unreadable paths for the UI: at most `PARTIAL_UI_LIMIT`, then a count of the rest.
    pub fn ui_list(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .unreadable
            .iter()
            .take(PARTIAL_UI_LIMIT)
            .map(|e| e.item.clone())
            .collect();
        if self.unreadable.len() > PARTIAL_UI_LIMIT {
            lines.push(format!(
                "and {} more (all are listed in Diagnostics)",
                self.unreadable.len() - PARTIAL_UI_LIMIT
            ));
        }
        lines
    }

    /// Every unreadable path with restic's reason, one per line, for Diagnostics.
    pub fn diag_lines(&self) -> Vec<String> {
        if let Some(e) = &self.retention_error {
            let mut v = self.unreadable_diag();
            v.push(format!("retention (restic forget --prune) failed: {e}"));
            return v;
        }
        self.unreadable_diag()
    }

    fn unreadable_diag(&self) -> Vec<String> {
        self.unreadable
            .iter()
            .map(|e| match &e.message {
                Some(m) => format!("could not read {}: {m}", e.item),
                None => format!("could not read {}", e.item),
            })
            .collect()
    }
}

/// Back up the job's sources into a new snapshot, reporting lifecycle phases to `on`.
/// Run this off the UI thread.
///
/// Reliability, per the research checklist: restic waits up to a minute for another lock
/// (`--retry-lock`); if the repo is still locked we clear stale locks once and retry (P0 #5), and
/// we never return until a structural integrity check passes (P0 #3) so a partial/corrupt upload
/// can never masquerade as a good backup. A partial run (some source files unreadable) keeps its
/// snapshot, is verified the same way, and comes back with the unreadable files listed.
pub fn run_backup<F: FnMut(BackupPhase)>(job: &BackupJob, mut on: F) -> Result<BackupReport> {
    let retry_lock = retry_lock_args(restic_version());
    let mut attempt = backup_once(job, &mut on, retry_lock)?;
    if attempt.exit == ResticExit::Locked {
        // Still locked after waiting: clear stale locks and try exactly once more.
        unlock_repo(job).context("clearing a stale repository lock")?;
        attempt = backup_once(job, &mut on, retry_lock)?;
    }
    if !attempt.exit.wrote_snapshot() {
        return Err(ResticError {
            exit: attempt.exit,
            message: failure_message(attempt.exit, &attempt.stderr, "backup"),
        }
        .into());
    }
    // Integrity gate: a backup is not "done" until the repository verifies.
    on(BackupPhase::Verifying);
    check_repo(job).context("verifying the backup after it was written")?;
    // Tally what this snapshot added to the "protected by Oortery" total. Best-effort: a failure
    // to record a vanity counter must never fail a verified backup.
    let _ = crate::sovereignty::record_protected(attempt.data_added);
    // Retention only after a verified snapshot, so pruning never runs on a repo that just failed.
    let retention_error = apply_retention(job).err().map(|e| format!("{e:#}"));
    Ok(BackupReport {
        snapshot: attempt.snapshot,
        partial: attempt.exit == ResticExit::Partial,
        unreadable: attempt.stderr.items,
        retention_error,
    })
}

/// One finished `restic backup` run.
struct Attempt {
    exit: ResticExit,
    stderr: ResticStderr,
    snapshot: String,
    /// Bytes restic actually added to the repo (`data_added` from its summary, 0 if absent).
    data_added: u64,
}

/// One restic backup attempt. Reports `Backing` progress; does not verify or recover (see
/// `run_backup`). Errors only when restic could not be run at all; how restic ended is in `exit`.
fn backup_once<F: FnMut(BackupPhase)>(
    job: &BackupJob,
    on: &mut F,
    retry_lock: &[&str],
) -> Result<Attempt> {
    let mut cmd = restic_cmd(job)?;
    cmd.arg("backup").arg("--json").args(retry_lock);
    // Skip anything the user excluded (build trees, caches). Blank patterns are ignored.
    for pat in &job.excludes {
        let pat = pat.trim();
        if !pat.is_empty() {
            cmd.arg("--exclude").arg(pat);
        }
    }
    // End of options: everything after `--` is a path, so a source beginning with `-` can never
    // be read as a restic flag (e.g. `-o rclone.program=...`, which would run an arbitrary binary).
    cmd.arg("--");
    for src in &job.sources {
        cmd.arg(src);
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning restic backup")?;

    // Drain stderr on its own thread so a verbose error cannot deadlock the stdout pipe.
    let mut err_pipe = child.stderr.take().expect("piped");
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err_pipe.read_to_string(&mut s);
        s
    });

    let stdout = child.stdout.take().expect("piped");
    let mut snapshot = String::new();
    let mut data_added = 0u64;
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        match v.get("message_type").and_then(|m| m.as_str()) {
            Some("status") => {
                if let Some(p) = v.get("percent_done").and_then(|x| x.as_f64()) {
                    on(BackupPhase::Backing(p));
                }
            }
            Some("summary") => {
                if let Some(id) = v.get("snapshot_id").and_then(|x| x.as_str()) {
                    snapshot = id.to_string();
                }
                // What this snapshot genuinely wrote to the repo (deduped/compressed), for the
                // "protected by Oortery" tally. Absent on very old restic: treat as zero.
                if let Some(n) = v.get("data_added").and_then(|x| x.as_u64()) {
                    data_added = n;
                }
            }
            _ => {}
        }
    }

    let status = child.wait().context("waiting for restic")?;
    let stderr = parse_restic_stderr(&err_thread.join().unwrap_or_default());
    let exit = ResticExit::from_status(status).refined(&stderr);
    Ok(Attempt {
        exit,
        stderr,
        snapshot,
        data_added,
    })
}

/// The repo's snapshots, newest first.
pub fn list_snapshots(job: &BackupJob) -> Result<Vec<Snapshot>> {
    let out = restic_cmd(job)?
        .args(["snapshots", "--json"])
        .output()
        .context("running restic snapshots")?;
    if !out.status.success() {
        bail!(
            "restic snapshots failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut snaps: Vec<Snapshot> = serde_json::from_slice(&out.stdout).unwrap_or_default();
    snaps.reverse();
    Ok(snaps)
}

/// Restore `snapshot_id` (or "latest") into `target`.
pub fn restore(job: &BackupJob, snapshot_id: &str, target: &str) -> Result<()> {
    // Backstop even if the GUI is bypassed: never restore onto the filesystem root, which would
    // overwrite live files at their original paths. The caller picks a specific folder.
    let t = target.trim();
    if t.is_empty() || t == "/" {
        bail!("refusing to restore into \"{target}\": choose a specific folder, not the filesystem root");
    }
    // `--` so the snapshot id (a positional) cannot be read as a flag.
    let out = restic_cmd(job)?
        .arg("restore")
        .arg("--target")
        .arg(target)
        .arg("--")
        .arg(snapshot_id)
        .output()
        .context("running restic restore")?;
    if !out.status.success() {
        bail!(
            "restic restore failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_sheet_writes_the_details_to_downloads() {
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev_home = std::env::var_os("HOME");
        let home = std::env::temp_dir().join(format!("oortery-sheet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("Downloads")).unwrap();
        std::env::set_var("HOME", &home);

        let path = write_recovery_sheet("My Photos", "/mnt/backups/photos", "ABCDE-12345").unwrap();
        // Restore HOME so other tests that rely on it are unaffected.
        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }

        assert!(
            path.ends_with("Downloads/Oortery-Recovery-My-Photos.txt"),
            "{path:?}"
        );
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("ABCDE-12345"), "{body}");
        assert!(body.contains("/mnt/backups/photos"), "{body}");
        assert!(body.contains("My Photos"), "{body}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Owner-found 2026-12-20: a Shared folder's snapshot store left by an earlier setup was
    /// "initialised" again with a fresh key (restic says "config file already exists"), so the
    /// next snapshot failed with a wrong password and the new recovery sheet could not open it.
    /// `init_new_repo` must refuse the existing store; `init_repo` keeps adopting it.
    #[test]
    fn a_new_snapshot_store_never_adopts_one_already_there() {
        if restic_path().is_none() {
            eprintln!("restic not installed; skipping");
            return;
        }
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-newrepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::env::set_var("XDG_CONFIG_HOME", base.join("cfg"));
        let job = |id: &str| BackupJob {
            id: id.into(),
            name: id.into(),
            sources: vec![base.join("data").to_string_lossy().into_owned()],
            repo: Endpoint::local(base.join("repo").to_string_lossy().into_owned()),
            excludes: Vec::new(),
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
            retention: None,
        };
        let (first, second) = (job("first"), job("second"));
        save_password(&first.id, "key-of-the-earlier-setup").unwrap();
        init_new_repo(&first).expect("a new store is created");
        save_password(&second.id, "a-fresh-key").unwrap();
        let e = init_new_repo(&second).unwrap_err().to_string();
        assert!(e.contains("already at") && e.contains("its own key"), "{e}");
        // The general Backups path still adopts an existing store (its password is the person's).
        init_repo(&second).expect("init_repo adopts an existing store as before");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn retention_keeps_only_what_the_policy_says_after_a_verified_backup() {
        if restic_path().is_none() {
            eprintln!("restic not installed; skipping");
            return;
        }
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-retention-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::env::set_var("XDG_CONFIG_HOME", base.join("cfg"));
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let mut job = BackupJob {
            id: "ret".into(),
            name: "Ret".into(),
            sources: vec![data.to_string_lossy().into_owned()],
            repo: Endpoint::local(base.join("repo").to_string_lossy().into_owned()),
            excludes: Vec::new(),
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
            retention: None,
        };
        save_password(&job.id, "esp-test-pw").unwrap();
        init_repo(&job).expect("init");
        for i in 0..3 {
            std::fs::write(data.join(format!("f{i}")), format!("v{i}")).unwrap();
            run_backup(&job, |_| {}).expect("backup");
        }
        assert_eq!(
            list_snapshots(&job).unwrap().len(),
            3,
            "no retention: everything kept"
        );
        // Three snapshots on the same day: keep-daily 1 keeps the newest of that day.
        job.retention = Some(Retention {
            keep_daily: 1,
            keep_weekly: 0,
        });
        std::fs::write(data.join("f3"), "v3").unwrap();
        let r = run_backup(&job, |_| {}).expect("backup with retention");
        assert!(r.retention_error.is_none(), "{r:?}");
        assert_eq!(list_snapshots(&job).unwrap().len(), 1);
        assert_eq!(
            Retention::standard().args(),
            vec!["--keep-daily", "30", "--keep-weekly", "52", "--prune"]
        );
        delete_password(&job.id);
        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn backup_snapshot_restore_roundtrip() {
        if restic_path().is_none() {
            eprintln!("restic not installed; skipping");
            return;
        }
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-backup-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", base.join("cfg"));
        let data = base.join("data");
        let repo = base.join("repo");
        let restored = base.join("restored");
        std::fs::create_dir_all(data.join("sub")).unwrap();
        std::fs::create_dir_all(&restored).unwrap();
        std::fs::write(data.join("a.txt"), b"a precious file").unwrap();
        std::fs::write(data.join("sub/b.txt"), b"nested").unwrap();

        let job = BackupJob {
            id: "test".into(),
            name: "Test".into(),
            sources: vec![data.to_string_lossy().into_owned()],
            repo: Endpoint::local(repo.to_string_lossy().into_owned()),
            excludes: Vec::new(),
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
            retention: None,
        };
        save_password(&job.id, "esp-test-pw").unwrap();
        init_repo(&job).expect("init");

        let mut seen_progress = false;
        let report = run_backup(&job, |_phase| seen_progress = true).expect("backup");
        assert!(!report.snapshot.is_empty(), "no snapshot id returned");
        assert!(!report.partial && report.warning().is_none(), "{report:?}");

        let snaps = list_snapshots(&job).expect("snapshots");
        assert_eq!(snaps.len(), 1);
        assert!(snaps[0].id.starts_with(&snaps[0].short_id));

        restore(&job, "latest", restored.to_str().unwrap()).expect("restore");
        let found = std::fs::read_dir(&restored)
            .unwrap()
            .flat_map(|e| walk(e.unwrap().path()))
            .any(|p| p.ends_with("a.txt"));
        assert!(found, "restored tree missing a.txt");
        let _ = seen_progress; // progress is best-effort; a tiny backup may finish in one status

        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_refuses_filesystem_root() {
        // The guard runs before restic is ever invoked, so this needs no repo/restic.
        let job = BackupJob {
            id: "r".into(),
            name: "R".into(),
            sources: vec![],
            repo: Endpoint::local("/tmp/repo"),
            excludes: Vec::new(),
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
            retention: None,
        };
        assert!(restore(&job, "latest", "/").is_err());
        assert!(restore(&job, "latest", "  ").is_err());
        assert!(restore(&job, "latest", "").is_err());
    }

    #[test]
    fn lock_error_classification() {
        assert!(is_lock_error(
            "Fatal: repository is already locked by PID 1"
        ));
        assert!(is_lock_error("unable to create lock in backend"));
        assert!(!is_lock_error("restic backup failed: connection refused"));
    }

    #[test]
    fn unlock_is_safe_on_clean_repo() {
        if restic_path().is_none() {
            eprintln!("restic not installed; skipping");
            return;
        }
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-unlock-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", base.join("cfg"));
        let repo = base.join("repo");
        let job = BackupJob {
            id: "unlock".into(),
            name: "Unlock".into(),
            sources: vec![],
            repo: Endpoint::local(repo.to_string_lossy().into_owned()),
            excludes: Vec::new(),
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
            retention: None,
        };
        save_password(&job.id, "pw").unwrap();
        init_repo(&job).expect("init");
        // No locks held: unlock is a safe no-op, and check passes on a fresh repo.
        unlock_repo(&job).expect("unlock clean repo");
        check_repo(&job).expect("check clean repo");
        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn check_detects_a_missing_pack() {
        if restic_path().is_none() {
            eprintln!("restic not installed; skipping");
            return;
        }
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-check-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", base.join("cfg"));
        let data = base.join("data");
        let repo = base.join("repo");
        std::fs::create_dir_all(&data).unwrap();
        // Enough unique bytes to make at least one data pack.
        for i in 0..64 {
            std::fs::write(
                data.join(format!("f{i}.bin")),
                format!("payload-{i}").repeat(512),
            )
            .unwrap();
        }
        let job = BackupJob {
            id: "check".into(),
            name: "Check".into(),
            sources: vec![data.to_string_lossy().into_owned()],
            repo: Endpoint::local(repo.to_string_lossy().into_owned()),
            excludes: Vec::new(),
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
            retention: None,
        };
        save_password(&job.id, "pw").unwrap();
        init_repo(&job).expect("init");
        // A good backup must pass its own integrity gate.
        run_backup(&job, |_phase| {}).expect("backup + verify");

        // Now simulate the restic-over-rclone corruption class: a referenced pack never
        // finished uploading. Delete one data pack and prove check_repo catches it.
        let packs: Vec<PathBuf> = walk(repo.join("data"));
        let victim = packs.first().expect("repo should have data packs").clone();
        std::fs::remove_file(&victim).expect("remove a pack");
        let err = check_repo(&job).expect_err("check must fail on a missing pack");
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("integrity check failed"),
            "unexpected error: {msg}"
        );

        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn backup_excludes_matching_paths() {
        if restic_path().is_none() {
            eprintln!("restic not installed; skipping");
            return;
        }
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-excl-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", base.join("cfg"));
        let data = base.join("data");
        let repo = base.join("repo");
        let restored = base.join("restored");
        std::fs::create_dir_all(data.join("node_modules/dep")).unwrap();
        std::fs::create_dir_all(&restored).unwrap();
        std::fs::write(data.join("keep.txt"), b"keep me").unwrap();
        std::fs::write(data.join("node_modules/dep/junk.js"), b"skip me").unwrap();

        let job = BackupJob {
            id: "excl".into(),
            name: "Excl".into(),
            sources: vec![data.to_string_lossy().into_owned()],
            repo: Endpoint::local(repo.to_string_lossy().into_owned()),
            excludes: vec!["node_modules".into()],
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
            retention: None,
        };
        save_password(&job.id, "pw").unwrap();
        init_repo(&job).expect("init");
        run_backup(&job, |_phase| {}).expect("backup + verify");

        restore(&job, "latest", restored.to_str().unwrap()).expect("restore");
        let files: Vec<PathBuf> = std::fs::read_dir(&restored)
            .unwrap()
            .flat_map(|e| walk(e.unwrap().path()))
            .collect();
        assert!(
            files.iter().any(|p| p.ends_with("keep.txt")),
            "kept file should be present"
        );
        assert!(
            !files
                .iter()
                .any(|p| p.to_string_lossy().contains("node_modules")),
            "excluded node_modules must not be in the snapshot"
        );

        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&base);
    }

    fn walk(p: PathBuf) -> Vec<PathBuf> {
        if p.is_dir() {
            std::fs::read_dir(&p)
                .map(|rd| rd.flat_map(|e| walk(e.unwrap().path())).collect())
                .unwrap_or_default()
        } else {
            vec![p]
        }
    }

    // --- D6: restic outcomes ------------------------------------------------------------------

    #[test]
    fn each_documented_exit_code_maps() {
        assert_eq!(ResticExit::from_code(Some(0)), ResticExit::Ok);
        assert_eq!(ResticExit::from_code(Some(1)), ResticExit::Failed(1));
        assert_eq!(ResticExit::from_code(Some(2)), ResticExit::Failed(2));
        assert_eq!(ResticExit::from_code(Some(3)), ResticExit::Partial);
        assert_eq!(ResticExit::from_code(Some(10)), ResticExit::NoRepo);
        assert_eq!(ResticExit::from_code(Some(11)), ResticExit::Locked);
        assert_eq!(ResticExit::from_code(Some(12)), ResticExit::WrongPassword);
        assert_eq!(ResticExit::from_code(Some(130)), ResticExit::Interrupted);
        // An unknown code MUST be treated as a failure (075_scripting.rst).
        assert_eq!(ResticExit::from_code(Some(42)), ResticExit::Failed(42));
        // Killed by a signal: no code at all.
        assert_eq!(ResticExit::from_code(None), ResticExit::Interrupted);
        // Only a written snapshot counts as a run that backed anything up.
        assert!(ResticExit::Ok.wrote_snapshot());
        assert!(ResticExit::Partial.wrote_snapshot());
        for e in [
            ResticExit::Interrupted,
            ResticExit::NoRepo,
            ResticExit::Locked,
            ResticExit::WrongPassword,
            ResticExit::Failed(1),
            ResticExit::Failed(42),
        ] {
            assert!(!e.wrote_snapshot(), "{e:?}");
        }
    }

    #[test]
    fn stderr_fixtures_give_items_and_message() {
        // restic 0.16: the Go error is an object with no message (sometimes empty).
        let v016 = concat!(
            r#"{"message_type":"error","error":{},"during":"archival","item":"/src/a.txt"}"#,
            "\n",
            r#"{"message_type":"error","error":{"Op":"open","Path":"/src/b.txt","Err":13},"during":"archival","item":"/src/b.txt"}"#,
            "\nWarning: at least one source file could not be read\n"
        );
        let p = parse_restic_stderr(v016);
        assert_eq!(
            p.items,
            vec![
                ResticItemError {
                    item: "/src/a.txt".into(),
                    message: None
                },
                ResticItemError {
                    item: "/src/b.txt".into(),
                    message: None
                },
            ]
        );
        assert_eq!(p.exit_message, None);
        assert_eq!(
            p.text,
            "Warning: at least one source file could not be read"
        );

        // restic 0.18+: the error carries a message, and the run ends with an exit_error.
        let v018 = concat!(
            r#"{"message_type":"error","error":{"message":"open /src/a.txt: permission denied"},"during":"archival","item":"/src/a.txt"}"#,
            "\n",
            r#"{"message_type":"exit_error","code":3,"message":"Warning: at least one source file could not be read"}"#,
            "\n"
        );
        let p = parse_restic_stderr(v018);
        assert_eq!(
            p.items,
            vec![ResticItemError {
                item: "/src/a.txt".into(),
                message: Some("open /src/a.txt: permission denied".into())
            }]
        );
        assert_eq!(
            p.exit_message.as_deref(),
            Some("Warning: at least one source file could not be read")
        );
        assert!(p.text.is_empty());

        // A fatal exit_error alone.
        let p = parse_restic_stderr(
            r#"{"message_type":"exit_error","code":12,"message":"Fatal: wrong password or no key found"}"#,
        );
        assert!(p.items.is_empty());
        assert_eq!(
            p.exit_message.as_deref(),
            Some("Fatal: wrong password or no key found")
        );
    }

    #[test]
    fn text_fallback_runs_only_without_exit_error() {
        // restic < 0.17: exit 1 and plain text. The wording decides.
        let old = parse_restic_stderr("Fatal: wrong password or no key found\n");
        assert_eq!(
            ResticExit::Failed(1).refined(&old),
            ResticExit::WrongPassword
        );
        let old = parse_restic_stderr(
            "Fatal: unable to create lock in backend: repository is already locked by PID 7\n",
        );
        assert_eq!(ResticExit::Failed(1).refined(&old), ResticExit::Locked);
        let old = parse_restic_stderr(
            "Fatal: unable to open config file: stat /r/config: no such file or directory\n\
             Is there a repository at the following location?\n/r\n",
        );
        assert_eq!(ResticExit::Failed(1).refined(&old), ResticExit::NoRepo);
        // A restic that sent exit_error already used its specific codes: exit 1 stays a failure
        // even when the text mentions a password.
        let new = parse_restic_stderr(
            r#"{"message_type":"exit_error","code":1,"message":"Fatal: wrong password in some other sense"}"#,
        );
        assert_eq!(ResticExit::Failed(1).refined(&new), ResticExit::Failed(1));
        // Only code 1 is refined.
        assert_eq!(ResticExit::Failed(2).refined(&old), ResticExit::Failed(2));
        assert_eq!(ResticExit::Ok.refined(&old), ResticExit::Ok);
    }

    #[test]
    fn messages_are_plain_and_unknown_codes_fail() {
        let none = ResticStderr::default();
        assert!(failure_message(ResticExit::WrongPassword, &none, "backup")
            .contains("password was not accepted"));
        assert!(failure_message(ResticExit::NoRepo, &none, "backup")
            .contains("No backup repository was found"));
        let said = parse_restic_stderr(
            r#"{"message_type":"exit_error","code":42,"message":"Fatal: something new"}"#,
        );
        assert_eq!(
            failure_message(ResticExit::Failed(42), &said, "backup"),
            "restic backup failed: Fatal: something new"
        );
        assert_eq!(
            failure_message(ResticExit::Failed(42), &none, "backup"),
            "restic backup failed (exit code 42)"
        );
    }

    #[test]
    fn retry_lock_only_from_restic_0_16() {
        assert_eq!(
            parse_restic_version("restic 0.16.4 compiled with go1.22.2 on linux/amd64"),
            Some((0, 16, 4))
        );
        assert_eq!(
            parse_restic_version("restic 0.20.0 compiled with go1.27.4 on linux/amd64"),
            Some((0, 20, 0))
        );
        assert_eq!(
            parse_restic_version("restic 0.17.0-dev (compiled manually)"),
            Some((0, 17, 0))
        );
        assert_eq!(parse_restic_version("garbage"), None);
        assert_eq!(
            retry_lock_args(Some((0, 16, 0))),
            &["--retry-lock", "1m"][..]
        );
        assert_eq!(
            retry_lock_args(Some((0, 20, 0))),
            &["--retry-lock", "1m"][..]
        );
        assert!(retry_lock_args(Some((0, 15, 2))).is_empty());
        assert!(retry_lock_args(None).is_empty());
    }

    #[test]
    fn partial_report_lists_at_most_twenty_in_the_ui_and_all_in_diag() {
        let unreadable: Vec<ResticItemError> = (0..25)
            .map(|i| ResticItemError {
                item: format!("/src/f{i}"),
                message: Some("permission denied".into()),
            })
            .collect();
        let r = BackupReport {
            snapshot: "abc".into(),
            partial: true,
            unreadable,
            retention_error: None,
        };
        assert_eq!(
            r.warning().as_deref(),
            Some("Backed up, but 25 files could not be read")
        );
        let ui = r.ui_list();
        assert_eq!(ui.len(), PARTIAL_UI_LIMIT + 1);
        assert_eq!(ui[19], "/src/f19");
        assert!(ui[20].starts_with("and 5 more"), "{}", ui[20]);
        let diag = r.diag_lines();
        assert_eq!(diag.len(), 25);
        assert_eq!(diag[24], "could not read /src/f24: permission denied");
        let clean = BackupReport {
            snapshot: "abc".into(),
            partial: false,
            unreadable: Vec::new(),
            retention_error: None,
        };
        assert!(clean.warning().is_none());
    }

    /// Restores the environment variables it changed when dropped, even if a test panics.
    struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvGuard {
        fn set(vars: &[(&'static str, std::ffi::OsString)]) -> Self {
            let saved = vars
                .iter()
                .map(|(k, v)| {
                    let old = std::env::var_os(k);
                    std::env::set_var(k, v);
                    (*k, old)
                })
                .collect();
            EnvGuard(saved)
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..) {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    /// A `restic` on PATH (in `dir`) running `script` as a shell script.
    fn restic_shim(dir: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("restic");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A shim that runs the real restic `bin`. As root it runs it without the capabilities that let
    /// root read any file (`setpriv`), so a mode-000 file is really unreadable to it.
    fn real_restic_shim(dir: &Path, bin: &Path) {
        let bin = bin.display();
        restic_shim(
            dir,
            &format!(
                "if [ \"$(id -u)\" = 0 ] && command -v setpriv >/dev/null; then\n\
                 exec setpriv --inh-caps=-all --bounding-set=-dac_override,-dac_read_search \"{bin}\" \"$@\"\n\
                 fi\nexec \"{bin}\" \"$@\""
            ),
        );
    }

    fn version_of(bin: &Path) -> Option<(u32, u32, u32)> {
        let out = Command::new(bin).arg("version").output().ok()?;
        parse_restic_version(&String::from_utf8_lossy(&out.stdout))
    }

    fn test_job(id: &str, data: &Path, repo: &Path) -> BackupJob {
        BackupJob {
            id: id.into(),
            name: id.into(),
            sources: vec![data.to_string_lossy().into_owned()],
            repo: Endpoint::local(repo.to_string_lossy().into_owned()),
            excludes: Vec::new(),
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
            retention: None,
        }
    }

    fn path_with(dir: &Path) -> std::ffi::OsString {
        let mut paths = vec![dir.to_path_buf()];
        if let Some(p) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&p));
        }
        std::env::join_paths(paths).unwrap()
    }

    #[test]
    fn a_killed_restic_is_interrupted_and_42_fails() {
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-restic-fake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bin = base.join("bin");
        let _g = EnvGuard::set(&[
            ("XDG_CONFIG_HOME", base.join("cfg").into_os_string()),
            ("PATH", path_with(&bin)),
        ]);
        save_password("fake", "pw").unwrap();
        let job = test_job("fake", &base.join("data"), &base.join("repo"));

        // Killed by a signal: no exit code, never a successful run.
        restic_shim(
            &bin,
            "[ \"$1\" = version ] && { echo 'restic 0.20.0 compiled with go'; exit 0; }\nkill -9 $$",
        );
        let err = run_backup(&job, |_| {}).expect_err("a killed restic must not succeed");
        let re = err.downcast_ref::<ResticError>().expect("typed error");
        assert_eq!(re.exit, ResticExit::Interrupted);
        assert!(re.message.contains("interrupted"), "{}", re.message);

        // An exit code restic does not document is a failure, with restic's own words.
        restic_shim(
            &bin,
            "[ \"$1\" = version ] && { echo 'restic 0.20.0 compiled with go'; exit 0; }\n\
             echo '{\"message_type\":\"exit_error\",\"code\":42,\"message\":\"Fatal: new thing\"}' >&2\nexit 42",
        );
        let err = run_backup(&job, |_| {}).expect_err("exit 42 must fail");
        let re = err.downcast_ref::<ResticError>().expect("typed error");
        assert_eq!(re.exit, ResticExit::Failed(42));
        assert_eq!(re.message, "restic backup failed: Fatal: new thing");

        // A lock that outlasts --retry-lock is cleared once and retried once.
        restic_shim(
            &bin,
            &format!(
                "[ \"$1\" = version ] && {{ echo 'restic 0.20.0 compiled with go'; exit 0; }}\n\
                 echo \"$@\" >> \"{log}\"\n\
                 case \"$*\" in *unlock*) exit 0;; esac\n\
                 exit 11",
                log = base.join("calls.log").display()
            ),
        );
        let err = run_backup(&job, |_| {}).expect_err("still locked");
        let re = err.downcast_ref::<ResticError>().expect("typed error");
        assert_eq!(re.exit, ResticExit::Locked);
        let calls = std::fs::read_to_string(base.join("calls.log")).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(lines.len(), 3, "backup, unlock, backup: {calls}");
        assert!(
            lines[0].contains("backup --json --retry-lock 1m"),
            "{calls}"
        );
        assert!(lines[1].contains("unlock"), "{calls}");
        assert!(
            lines[2].contains("backup --json --retry-lock 1m"),
            "{calls}"
        );

        drop(_g);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Integration against the BUNDLED restic (0.20.0 in the AppImage). Point
    /// OORTERY_TEST_RESTIC at that binary; skipped when it is not set.
    #[test]
    fn bundled_restic_partial_backup_keeps_snapshot_and_lists_the_file() {
        let Some(real) = std::env::var_os("OORTERY_TEST_RESTIC").map(PathBuf::from) else {
            eprintln!("OORTERY_TEST_RESTIC not set; skipping the bundled-restic integration");
            return;
        };
        let Some(version) = version_of(&real) else {
            eprintln!("{} does not run; skipping", real.display());
            return;
        };
        eprintln!(
            "bundled-restic integration uses {} {version:?}",
            real.display()
        );
        assert!(
            version >= (0, 17, 1),
            "OORTERY_TEST_RESTIC must be restic 0.17.1+"
        );
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-restic-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bin = base.join("bin");
        real_restic_shim(&bin, &real);
        let _g = EnvGuard::set(&[
            ("XDG_CONFIG_HOME", base.join("cfg").into_os_string()),
            ("XDG_CACHE_HOME", base.join("cache").into_os_string()),
            ("PATH", path_with(&bin)),
        ]);
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("ok.txt"), b"readable").unwrap();
        let locked = data.join("unreadable.txt");
        std::fs::write(&locked, b"secret").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let job = test_job("partial", &data, &base.join("repo"));
        save_password(&job.id, "right").unwrap();
        init_repo(&job).expect("init");

        let mut verified = false;
        let report = run_backup(&job, |p| {
            if matches!(p, BackupPhase::Verifying) {
                verified = true;
            }
        })
        .expect("a partial backup still succeeds with a warning");
        assert!(report.partial, "{report:?}");
        assert!(verified, "the verify gate must run on a partial backup");
        let unreadable = locked.to_string_lossy().into_owned();
        assert!(
            report.unreadable.iter().any(|e| e.item == unreadable),
            "{report:?}"
        );
        assert_eq!(
            report.warning().as_deref(),
            Some("Backed up, but 1 file could not be read")
        );
        let snaps = list_snapshots(&job).expect("snapshots");
        assert_eq!(snaps.len(), 1, "the partial snapshot is kept");
        assert_eq!(snaps[0].id, report.snapshot);

        // The wrong password is named as such (exit 12 on this restic).
        save_password(&job.id, "wrong").unwrap();
        let err = run_backup(&job, |_| {}).expect_err("wrong password");
        let re = err.downcast_ref::<ResticError>().expect("typed error");
        assert_eq!(re.exit, ResticExit::WrongPassword);
        assert!(re.message.contains("password was not accepted"));

        drop(_g);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Integration against restic older than 0.17 (the forge PATH has 0.16.4), where a wrong
    /// password is plain exit 1. OORTERY_TEST_RESTIC_OLD overrides which binary; skipped when no
    /// restic older than 0.17 is found.
    #[test]
    fn old_restic_wrong_password_still_gets_the_right_message() {
        let real = std::env::var_os("OORTERY_TEST_RESTIC_OLD")
            .map(PathBuf::from)
            .or_else(|| restic_path().map(PathBuf::from));
        let Some(real) = real else {
            eprintln!("no restic found; skipping");
            return;
        };
        match version_of(&real) {
            Some(v) if v < (0, 17, 0) => {
                eprintln!("old-restic integration uses {} {v:?}", real.display())
            }
            other => {
                eprintln!(
                    "{} is {other:?}, not older than 0.17; skipping",
                    real.display()
                );
                return;
            }
        }
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-restic-oldpw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bin = base.join("bin");
        real_restic_shim(&bin, &real);
        let _g = EnvGuard::set(&[
            ("XDG_CONFIG_HOME", base.join("cfg").into_os_string()),
            ("XDG_CACHE_HOME", base.join("cache").into_os_string()),
            ("PATH", path_with(&bin)),
        ]);
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("a.txt"), b"a").unwrap();
        let job = test_job("oldpw", &data, &base.join("repo"));
        save_password(&job.id, "right").unwrap();
        init_repo(&job).expect("init");
        save_password(&job.id, "wrong").unwrap();
        let err = run_backup(&job, |_| {}).expect_err("wrong password");
        let re = err.downcast_ref::<ResticError>().expect("typed error");
        assert_eq!(re.exit, ResticExit::WrongPassword);
        assert!(re.message.contains("password was not accepted"));

        drop(_g);
        let _ = std::fs::remove_dir_all(&base);
    }

    // --- D7: secret files ---------------------------------------------------------------------

    #[cfg(unix)]
    fn mode_of(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn password_file_replaces_a_0644_file_with_a_0600_one() {
        use std::os::unix::fs::PermissionsExt;
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("esp-pwfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let _g = EnvGuard::set(&[("XDG_CONFIG_HOME", base.clone().into_os_string())]);
        let path = password_file("pw").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        write_password_file("pw", "new-secret").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new-secret");
        assert_eq!(mode_of(&path), 0o600);
        // No temp file is left beside it.
        let left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");

        drop(_g);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_leaves_the_old_password_file() {
        let base = std::env::temp_dir().join(format!("esp-pwfail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let path = base.join("backup-x.pw");
        std::fs::write(&path, "old").unwrap();
        let err = replace_secret_file(&path, |f| {
            f.write_all(b"half")?;
            Err(std::io::Error::other("disk full (simulated)"))
        })
        .expect_err("the write failed");
        assert!(format!("{err:#}").contains("disk full"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        let left: Vec<_> = std::fs::read_dir(&base)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 1, "the temp file is removed: {left:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn recovery_sheets_are_0600_and_never_overwritten() {
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("oortery-sheet2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("Downloads")).unwrap();
        let _g = EnvGuard::set(&[("HOME", home.clone().into_os_string())]);

        let first = write_recovery_sheet("Photos!", "/r1", "KEY-ONE").unwrap();
        let second = write_recovery_sheet("Photos?", "/r2", "KEY-TWO").unwrap();
        assert!(
            first.ends_with("Downloads/Oortery-Recovery-Photos-.txt"),
            "{first:?}"
        );
        assert!(
            second.ends_with("Downloads/Oortery-Recovery-Photos- (2).txt"),
            "{second:?}"
        );
        assert_eq!(mode_of(&first), 0o600);
        assert_eq!(mode_of(&second), 0o600);
        assert!(std::fs::read_to_string(&first).unwrap().contains("KEY-ONE"));
        assert!(std::fs::read_to_string(&second)
            .unwrap()
            .contains("KEY-TWO"));
        // A third goes to " (3)", and the first two stay as they were.
        let third = write_recovery_sheet("Photos.", "/r3", "KEY-THREE").unwrap();
        assert!(
            third.ends_with("Oortery-Recovery-Photos- (3).txt"),
            "{third:?}"
        );
        assert!(std::fs::read_to_string(&first).unwrap().contains("KEY-ONE"));

        drop(_g);
        let _ = std::fs::remove_dir_all(&home);
    }
}
