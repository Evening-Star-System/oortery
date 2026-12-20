//! The operations engine: one `rclone rcd` daemon, driven by `rclone rc` subcommands.
//!
//! The foundation committed operations to rclone's remote-control API. We keep the core's
//! style (shell out to the rclone binary, parse JSON) rather than add an HTTP client: the
//! rclone binary is its own rc client. One daemon per app session will later serve mounts,
//! backups, and the Activity stream, not just syncs.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::jobs::Job;
use std::sync::OnceLock;

/// The rc daemon is authenticated so another local user cannot drive it (it can read every
/// remote's stored OAuth token and delete data). The username is fixed; the password is a
/// per-session random secret. Both are passed to rclone via the child process ENVIRONMENT,
/// never argv, so the secret never appears in world-readable `/proc/<pid>/cmdline`.
const RC_USER: &str = "oortery";
static RC_SECRET: OnceLock<String> = OnceLock::new();

/// The session rc password: generated once on first use and reused for the daemon and every
/// client call (so it stays valid across a daemon respawn).
fn rc_secret() -> &'static str {
    RC_SECRET.get_or_init(|| {
        let mut buf = [0u8; 24];
        getrandom::getrandom(&mut buf).expect("getrandom for the rc session secret");
        buf.iter().map(|b| format!("{b:02x}")).collect()
    })
}

/// A running `rclone rcd` the app talks to over loopback. Stopped gracefully (SIGTERM, so rclone
/// unmounts its mounts) by `shutdown`, or in the background on drop.
pub struct Rcd {
    port: u16,
    /// `None` once a `Stopper` has taken it (shutdown started).
    child: std::cell::RefCell<Option<Child>>,
}

/// Everything needed to stop a daemon, detached from the (non-Send) `Rcd` so the slow part can run
/// on a worker thread and never block the UI.
pub struct Stopper {
    port: u16,
    child: Child,
}

impl Stopper {
    /// Stop the daemon the graceful way and clean up after it. rclone traps SIGTERM and unmounts each
    /// mount (lib/atexit + mountlib finalise), but it cannot unmount a BUSY mount (a file manager
    /// open inside it) and then exits leaving a stale FUSE entry. So: note our mount points first,
    /// SIGTERM, wait up to `grace` (then SIGKILL), and lazily detach any of our points still present.
    /// Returns how many leftovers it detached.
    pub fn run(mut self, grace: Duration) -> usize {
        let points: Vec<String> = rc_at_timeout(
            self.port,
            "mount/listmounts",
            serde_json::json!({}),
            Duration::from_secs(3),
        )
        .ok()
        .and_then(|v| v.get("mountPoints").and_then(|a| a.as_array()).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|m| m.get("MountPoint")?.as_str().map(str::to_string))
        .collect();
        terminate(&mut self.child, grace);
        let Some(kernel) = os_mount_points() else {
            return 0;
        };
        points
            .iter()
            .filter(|p| kernel.contains(&canonical_mountpoint(Path::new(p))))
            .filter(|p| lazy_unmount(p))
            .count()
    }
}

/// SIGTERM `child`, reap it within `grace`, else SIGKILL and reap.
fn terminate(child: &mut Child, grace: Duration) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// How to start the daemon. `Default` is rclone's own defaults (its cache dir, no log file), which is
/// what tests rely on: they isolate rclone through `RCLONE_CACHE_DIR` / `RCLONE_CONFIG`, and an explicit
/// `--cache-dir` would override that.
#[derive(Clone, Debug, Default)]
pub struct RcdOpts {
    /// `--cache-dir`: the VFS cache root. None keeps rclone's default (or `RCLONE_CACHE_DIR`).
    pub cache_dir: Option<PathBuf>,
    /// Directory for rclone's own log file and the stderr capture. None: no log file, stderr dropped.
    pub log_dir: Option<PathBuf>,
    /// Further rclone flags, appended as given (tests; advanced use).
    pub extra_args: Vec<String>,
}

impl Rcd {
    /// Start a daemon with rclone's defaults on a free loopback port and wait until it answers.
    pub fn start() -> Result<Rcd> {
        Rcd::start_with(&RcdOpts::default())
    }

    /// Start a daemon with `opts` on a free loopback port and wait until it answers.
    pub fn start_with(opts: &RcdOpts) -> Result<Rcd> {
        let port = free_loopback_port().context("finding a free loopback port for rcd")?;
        let addr = format!("127.0.0.1:{port}");
        let mut cmd = Command::new("rclone");
        cmd.args(["rcd", "--rc-addr", &addr])
            .env("RCLONE_RC_USER", RC_USER)
            .env("RCLONE_RC_PASS", rc_secret())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(dir) = &opts.cache_dir {
            cmd.arg("--cache-dir").arg(dir);
        }
        let mut stderr_path = None;
        if let Some(dir) = &opts.log_dir {
            let version = crate::rclonelog::installed_version();
            let path = crate::rclonelog::prepare(dir, version)
                .with_context(|| format!("preparing the log folder {}", dir.display()))?;
            let file = std::fs::File::create(&path)
                .with_context(|| format!("creating {}", path.display()))?;
            cmd.args(crate::rclonelog::log_args(dir, version))
                .stderr(Stdio::from(file));
            stderr_path = Some(path);
        }
        // Drop is our graceful shutdown, but it does not run if the app dies by signal or
        // crash. On Linux, ask the kernel to send the daemon SIGTERM when its parent (this
        // app) exits, so no orphaned rcd can linger.
        #[cfg(target_os = "linux")]
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.args(&opts.extra_args);
        let child = cmd.spawn().context("failed to spawn `rclone rcd`")?;
        let rcd = Rcd {
            port,
            child: std::cell::RefCell::new(Some(child)),
        };
        if let Err(e) = rcd.await_ready() {
            // Say what rclone said: an unknown flag or a bad config shows up only on its stderr.
            let said = stderr_path
                .as_deref()
                .map(|p| crate::rclonelog::stderr_head(p, 5))
                .unwrap_or_default();
            if said.trim().is_empty() {
                return Err(e.context("rcd did not become ready in time"));
            }
            return Err(e.context(format!("rcd did not start: {said}")));
        }
        Ok(rcd)
    }

    /// The VFS cache root rclone says it is using (rc `config/paths`).
    pub fn reported_cache_dir(&self) -> Option<String> {
        cache_dir_at(self.port)
    }

    /// The daemon's process id, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.child.borrow().as_ref().map(|c| c.id())
    }

    /// The loopback port the daemon listens on. A worker thread can talk to the daemon with
    /// just this (via `rc_at`), without holding the non-Send handle.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Call an rc command with a JSON object of params; return the parsed JSON reply.
    pub fn rc(&self, command: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        rc_at(self.port, command, params)
    }

    fn await_ready(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.rc("rc/noop", serde_json::json!({})).is_ok() {
                return Ok(());
            }
            // rclone refused to start (bad flag, bad config): no point waiting out the deadline.
            if let Some(child) = self.child.borrow_mut().as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    bail!("rclone rcd exited at start ({status})");
                }
            }
            if Instant::now() > deadline {
                bail!("timed out waiting for rcd on port {}", self.port);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Start `job` asynchronously, tagged with `group` so its stats can be queried apart
    /// from any other running job. Returns the rcd job id to poll.
    ///
    /// The destination backend decides throttle/retry limits: a touchy backend (Proton,
    /// Drive) is dialed down so a many-small-files run cannot hammer it into the documented
    /// hang. See `tuning`.
    pub fn start_job(&self, job: &Job, group: &str) -> Result<i64> {
        self.start_job_planned(job, group, None)
    }

    /// Start `job`, transferring ONLY the files a smart-sync `plan` selected (when given). The
    /// manifest has already decided those changed, so rclone transfers them unconditionally.
    pub fn start_job_planned(
        &self,
        job: &Job,
        group: &str,
        plan: Option<&crate::smart::Plan>,
    ) -> Result<i64> {
        // Refuse a destructive Mirror whose local source is empty/unmounted, so rclone cannot
        // delete the whole destination to match it. Applies to every run path (manual + scheduled).
        crate::jobs::guard_local_mirror_source(job)?;
        // A job may not write into a Shared folder or its cloud copies (two writers on one tree).
        if let Some(why) = crate::sharedcfg::load()
            .ok()
            .and_then(|f| crate::sharedcfg::job_overlap(job, &f))
        {
            anyhow::bail!(why);
        }
        let backend = crate::tuning::backend_of(self.port, job.dst.remote.as_deref());
        let mut config = crate::tuning::tuning_for(&backend).as_rc_config();
        let overrides = plan.and_then(crate::smart::rc_overrides);
        if let Some((_, extra)) = &overrides {
            if let (serde_json::Value::Object(cfg), serde_json::Value::Object(extra)) =
                (&mut config, extra)
            {
                cfg.extend(extra.clone());
            }
        }
        let mut params = serde_json::json!({
            "srcFs": job.src.fs(),
            "dstFs": job.dst.fs(),
            "_async": true,
            "_group": group,
        });
        if let (Some(obj), serde_json::Value::Object(cfg)) = (params.as_object_mut(), &config) {
            if !cfg.is_empty() {
                obj.insert("_config".into(), config.clone());
            }
        }
        if let (Some(obj), Some((filter, _))) = (params.as_object_mut(), &overrides) {
            obj.insert("_filter".into(), filter.clone());
        }
        if job.mode == crate::jobs::SyncMode::Mirror {
            // A Mirror whose REMOTE source lists nothing would empty the destination: refuse.
            if job.src.remote.is_some() {
                let listed = self.rc(
                    "operations/list",
                    serde_json::json!({ "fs": job.src.fs(), "remote": "", "opt": { "noModTime": true, "noMimeType": true } }),
                )?;
                let empty = listed
                    .get("list")
                    .and_then(|l| l.as_array())
                    .map(|a| a.is_empty())
                    .unwrap_or(true);
                if empty {
                    anyhow::bail!(
                        "the source \"{}\" lists nothing; refusing to Mirror so the destination is not wiped",
                        job.src.display()
                    );
                }
            }
            // Everything a Mirror replaces or deletes is kept in a dated archive inside the
            // destination's hidden `.oortery`, which a filter keeps out of the Mirror itself.
            let archive = job.dst.mirror_archive(&crate::updater::stamp_now());
            if let Some(obj) = params.as_object_mut() {
                let cfg = obj
                    .entry("_config")
                    .or_insert_with(|| serde_json::json!({}));
                cfg["BackupDir"] = serde_json::json!(archive);
                let filter = obj
                    .entry("_filter")
                    .or_insert_with(|| serde_json::json!({}));
                let includes = filter
                    .get("FilterRule")
                    .and_then(|r| r.as_array())
                    .is_some_and(|r| {
                        r.iter()
                            .any(|x| x.as_str().is_some_and(|x| x.starts_with('+')))
                    })
                    || filter.get("IncludeRule").is_some()
                    || filter.get("IncludeFrom").is_some();
                if includes
                    || filter.get("FilesFrom").is_some()
                    || filter.get("FilesFromRaw").is_some()
                {
                    anyhow::bail!(
                        "this Mirror picks which files to include, which rclone cannot combine with \
                         keeping Oortery's archive inside the destination; use Copy for it instead"
                    );
                }
                // Oortery's own folder first: rclone refuses the archive if a person's include rule
                // came before it.
                let mut rules = vec![serde_json::json!("- /.oortery/**")];
                if let Some(old) = filter.get("FilterRule").and_then(|r| r.as_array()) {
                    rules.extend(old.iter().cloned());
                }
                filter["FilterRule"] = serde_json::json!(rules);
            }
        }
        let reply = self.rc(job.mode.rc_command(), params)?;
        reply
            .get("jobid")
            .and_then(|v| v.as_i64())
            .context("rcd did not return a jobid")
    }

    /// Current status of a running or finished job.
    pub fn job_status(&self, jobid: i64) -> Result<JobStatus> {
        let reply = self.rc("job/status", serde_json::json!({ "jobid": jobid }))?;
        serde_json::from_value(reply).context("parsing job/status")
    }

    /// Transfer stats for a job's `group`. Missing or empty stats read as zeroed.
    pub fn job_stats(&self, group: &str) -> JobStats {
        self.rc("core/stats", serde_json::json!({ "group": group }))
            .ok()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }
}

impl Rcd {
    /// Take the daemon out for stopping. `None` if a stop already started (idempotent).
    pub fn stopper(&self) -> Option<Stopper> {
        self.child.borrow_mut().take().map(|child| Stopper {
            port: self.port,
            child,
        })
    }

    /// Stop the daemon gracefully, blocking up to `grace` plus a few seconds. Never call this on the
    /// UI thread; take a `stopper()` and run it on a worker instead.
    pub fn shutdown(&self, grace: Duration) -> usize {
        self.stopper().map(|s| s.run(grace)).unwrap_or(0)
    }
}

impl Drop for Rcd {
    /// Never blocks: the graceful stop runs on a detached worker thread. If the whole process is
    /// exiting, the kernel's PDEATHSIG (SIGTERM) still reaches the daemon.
    fn drop(&mut self) {
        if let Some(stopper) = self.stopper() {
            std::thread::spawn(move || stopper.run(Duration::from_secs(5)));
        }
    }
}

/// Lifecycle of a job, from `job/status`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct JobStatus {
    pub finished: bool,
    pub success: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub duration: f64,
}

/// Transfer progress for a job, from `core/stats`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct JobStats {
    #[serde(default)]
    pub bytes: i64,
    #[serde(default, rename = "totalBytes")]
    pub total_bytes: i64,
    /// Bytes per second.
    #[serde(default)]
    pub speed: f64,
    /// Seconds remaining, if rclone can estimate it.
    #[serde(default)]
    pub eta: Option<f64>,
    #[serde(default)]
    pub transfers: i64,
    #[serde(default, rename = "totalTransfers")]
    pub total_transfers: i64,
}

impl JobStats {
    /// Fraction done in [0.0, 1.0], by bytes when known, else 0.0.
    pub fn fraction(&self) -> f64 {
        if self.total_bytes > 0 {
            (self.bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// True once rclone knows the total size, so a determinate fraction is meaningful. Until then
    /// (it has not finished scanning, or the backend does not report a total) the UI should show an
    /// indeterminate/pulsing bar rather than a bar stuck at 0.
    pub fn total_known(&self) -> bool {
        self.total_bytes > 0
    }

    /// Bytes are moving but rclone has no total yet: show motion, not a frozen 0.
    pub fn active_without_total(&self) -> bool {
        self.total_bytes <= 0 && self.bytes > 0
    }
}

fn free_loopback_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("binding a probe socket")?;
    Ok(listener.local_addr()?.port())
}

/// Make one rc call against a daemon on `port`. Free-standing so a worker thread can drive
/// the daemon (e.g. a blocking OAuth sign-in) with just the port number.
pub fn rc_at(port: u16, command: &str, params: serde_json::Value) -> Result<serde_json::Value> {
    let url = format!("http://127.0.0.1:{port}/");
    let out = Command::new("rclone")
        .args(["rc", "--url", &url, "--json", &params.to_string(), command])
        .env("RCLONE_RC_USER", RC_USER)
        .env("RCLONE_RC_PASS", rc_secret())
        .output()
        .with_context(|| format!("failed to run `rclone rc {command}`"))?;
    if !out.status.success() {
        bail!(
            "rclone rc {command} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    if out.stdout.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_slice(&out.stdout)
        .with_context(|| format!("parsing `rclone rc {command}` reply"))
}

/// Anything that can make rc calls: the owned daemon (`Rcd`) on the UI thread, or `RcPort` (just
/// the loopback port, `Send` + `Copy`) on a worker thread for long runs.
pub trait RcApi {
    fn rc_call(&self, command: &str, params: serde_json::Value) -> Result<serde_json::Value>;

    fn job_status_of(&self, jobid: i64) -> Result<JobStatus> {
        let reply = self.rc_call("job/status", serde_json::json!({ "jobid": jobid }))?;
        serde_json::from_value(reply).context("parsing job/status")
    }
}

/// An rc endpoint by port only, safe to move to a worker thread.
#[derive(Clone, Copy, Debug)]
pub struct RcPort(pub u16);

impl RcApi for RcPort {
    fn rc_call(&self, command: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        rc_at(self.0, command, params)
    }
}

impl RcApi for Rcd {
    fn rc_call(&self, command: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        self.rc(command, params)
    }
}

/// `rc_at` with a deadline: a wedged daemon (the known Internxt listing freeze) must not hang the
/// caller. The `rclone rc` client is killed at the deadline and the call returns Err.
pub fn rc_at_timeout(
    port: u16,
    command: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value> {
    use std::io::Read;
    let url = format!("http://127.0.0.1:{port}/");
    let mut child = Command::new("rclone")
        .args(["rc", "--url", &url, "--json", &params.to_string(), command])
        .env("RCLONE_RC_USER", RC_USER)
        .env("RCLONE_RC_PASS", rc_secret())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run `rclone rc {command}`"))?;
    // Drain both pipes on threads so a large reply cannot fill the pipe and block the child.
    let mut out_pipe = child.stdout.take().context("rc stdout")?;
    let mut err_pipe = child.stderr.take().context("rc stderr")?;
    let out_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out_pipe.read_to_end(&mut b);
        b
    });
    let err_t = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err_pipe.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("rclone rc {command} timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stdout = out_t.join().unwrap_or_default();
    let stderr = err_t.join().unwrap_or_default();
    if !status.success() {
        bail!(
            "rclone rc {command} failed: {}",
            String::from_utf8_lossy(&stderr).trim()
        );
    }
    if stdout.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_slice(&stdout).with_context(|| format!("parsing `rclone rc {command}` reply"))
}

/// Does the daemon on `port` still answer (within 3 s)? Blocking; call off the UI thread.
pub fn is_alive(port: u16) -> bool {
    rc_at_timeout(
        port,
        "rc/noop",
        serde_json::json!({}),
        Duration::from_secs(3),
    )
    .is_ok()
}

/// A subdirectory, for the folder browser.
#[derive(Clone, Debug)]
pub struct DirEntry {
    /// The folder's own name (what to show).
    pub name: String,
    /// Its full path relative to the fs root (what to descend into).
    pub path: String,
}

/// List the subdirectories of `path` under `fs` (fs is a root: `"remote:"` or `"/"`),
/// via a daemon on `port`. Free-standing so a worker thread can browse without the handle.
/// Sorted by name; files are excluded.
/// The `operations/list` request for a folder pick. A folder picker only needs directory names, so
/// rclone is told to skip modification times and MIME types, which it would otherwise fetch per entry
/// (extra, often slow, per-item work on many cloud backends). Separated out so the exact wire request
/// is unit-testable, in both debug and release.
fn list_request(fs: &str, path: &str) -> serde_json::Value {
    serde_json::json!({
        "fs": fs,
        "remote": path,
        "opt": { "dirsOnly": true, "noModTime": true, "noMimeType": true },
    })
}

pub fn list_dirs(port: u16, fs: &str, path: &str) -> Result<Vec<DirEntry>> {
    let reply = rc_at(port, "operations/list", list_request(fs, path))?;
    let items = reply
        .get("list")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut dirs: Vec<DirEntry> = items
        .iter()
        .filter_map(|e| {
            Some(DirEntry {
                name: e.get("Name")?.as_str()?.to_string(),
                path: e.get("Path")?.as_str()?.to_string(),
            })
        })
        .collect();
    dirs.sort_by_key(|d| d.name.to_lowercase());
    Ok(dirs)
}

/// A live FUSE mount, from `mount/listmounts`.
#[derive(Clone, Debug)]
pub struct Mount {
    /// The fs that is mounted, e.g. "gdrive:".
    pub fs: String,
    /// Where it is mounted on this computer.
    pub mount_point: String,
}

/// Mount `fs` (e.g. "gdrive:") at `mount_point` through the daemon on `port`. The mount
/// lives as long as the daemon does.
pub fn mount(port: u16, fs: &str, mount_point: &str) -> Result<()> {
    prepare_mountpoint(mount_point)?;
    // Tune the VFS/FUSE mount per backend so a file manager browsing a large folder over a slow
    // backend (WebDAV, how Internxt is reached) does not storm the daemon and freeze. `fs` is
    // "<remote>:<path>"; a bare local path (no remote prefix) resolves to the local backend,
    // which gets no overrides. See tuning::mount_tuning_for.
    // A failed lookup must not silently mount a cloud remote with no cache (write-back would be off).
    let remote = remote_of(fs);
    let backend = crate::tuning::backend_of_checked(port, remote)
        .with_context(|| format!("reading the settings of {fs}"))?;
    let (vfs_opt, mount_opt) = crate::tuning::mount_tuning_for(&backend).as_rc_params();
    rc_at(
        port,
        "mount/mount",
        serde_json::json!({
            "fs": fs,
            "mountPoint": mount_point,
            "vfsOpt": vfs_opt,
            "mountOpt": mount_opt,
        }),
    )?;
    Ok(())
}

/// The remote name of an fs string ("name:path"), or None for a bare local path.
pub fn remote_of(fs: &str) -> Option<&str> {
    match fs.split_once(':') {
        Some((name, _)) if !name.is_empty() && !name.contains('/') => Some(name),
        _ => None,
    }
}

/// Ensure `mount_point` is an empty directory ready to mount onto. A previous session can leave a
/// dead FUSE mount here (the daemon was killed before it could unmount): the kernel keeps a stale
/// entry, so the path cannot be stat'd and `create_dir_all` reports "File exists (os error 17)".
/// We detach a stale mount with a lazy, root-free `fusermount -uz` (harmless when nothing is
/// mounted there) and retry once, so a re-mount after an unclean exit just works.
fn prepare_mountpoint(mount_point: &str) -> Result<()> {
    if std::fs::create_dir_all(mount_point).is_ok() {
        return Ok(());
    }
    lazy_unmount(mount_point);
    std::fs::create_dir_all(mount_point)
        .with_context(|| format!("preparing mountpoint {mount_point}"))
}

/// Detach a FUSE mount lazily, without root: it unmounts immediately from the namespace and
/// finishes cleanup when the last open handle closes (the same thing the desktop's "eject" does for
/// a busy drive). `fusermount` ships with FUSE, which rclone already needs to mount at all; newer
/// systems name it `fusermount3`. Returns whether a detach succeeded. Harmless when nothing is
/// mounted there (both programs just error and we return false).
pub(crate) fn lazy_unmount(mount_point: &str) -> bool {
    for prog in ["fusermount3", "fusermount"] {
        let ok = Command::new(prog)
            .args(["-u", "-z", mount_point])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return true;
        }
    }
    false
}

/// How an unmount ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unmounted {
    /// rclone unmounted it (its VFS flushed and shut down).
    Clean,
    /// Something held it open, so it was detached lazily: it disappears once the last handle closes,
    /// and a file still open there may finish writing into a VFS that no longer uploads it.
    Detached,
}

/// Unmount whatever is at `mount_point`. A clean unmount is tried first (it flushes rclone's VFS),
/// but it fails with "Device or resource busy" when something holds the mount open (a file manager
/// viewing it, a terminal cd'd into it). In that case fall back to a lazy detach, which always
/// succeeds and completes when the last handle closes, so Unmount is never stuck.
pub fn unmount(port: u16, mount_point: &str) -> Result<Unmounted> {
    match rc_at(
        port,
        "mount/unmount",
        serde_json::json!({ "mountPoint": mount_point }),
    ) {
        Ok(_) => Ok(Unmounted::Clean),
        Err(clean_err) => {
            if lazy_unmount(mount_point) {
                Ok(Unmounted::Detached)
            } else {
                Err(clean_err)
            }
        }
    }
}

/// Pre-warm a mount's cache: ask the VFS to enumerate `dir` recursively under `fs`, so the slow
/// server-side listing (minutes on Internxt/WebDAV for a big folder) happens now, in the background,
/// instead of when the user first browses. `fs` is the mounted `remote:root` (the same string passed
/// to `mount`); an empty `dir` warms the whole mount. Meant to be called off the UI thread after a
/// mount comes up; best-effort for the caller.
pub fn refresh_vfs(port: u16, fs: &str, dir: &str) -> Result<()> {
    // vfs/refresh reads `recursive` as a STRING ("true"), not a JSON bool, so pass it as one.
    let mut params = serde_json::json!({ "fs": fs, "recursive": "true" });
    if !dir.is_empty() {
        params["dir"] = dir.into();
    }
    rc_at(port, "vfs/refresh", params)?;
    Ok(())
}

/// Pause or resume all transfers by setting the daemon's bandwidth limit. `"1"` throttles to a
/// crawl (an effective pause: in-flight transfers freeze and resume cleanly); `"off"` lifts it.
/// rclone has no hard pause, so this is the standard freeze/resume; a stopped job would instead
/// have to be re-run.
pub fn set_transfer_rate(port: u16, rate: &str) -> Result<()> {
    rc_at(port, "core/bwlimit", serde_json::json!({ "rate": rate }))?;
    Ok(())
}

/// Pause one specific upload: stop every job in `group` (the `_group` tag a sync was started with).
/// Unlike `set_transfer_rate` (a global bandwidth throttle) this is a real, per-upload stop; re-running
/// the job resumes it, skipping files already copied. rclone has no per-FILE pause, so a single job
/// is the finest grain available. Idempotent: stopping an already-finished group is a no-op.
pub fn stop_group(port: u16, group: &str) -> Result<()> {
    rc_at(port, "job/stopgroup", serde_json::json!({ "group": group }))?;
    Ok(())
}

/// The mounts the daemon serves, used to map a live mount point back to its `fs`. This is the
/// daemon's registry, which can lag reality (see `is_mounted`); for "is it actually mounted" use
/// `is_mounted` / `mounted_among`, not this.
/// The cache root the daemon on `port` says it is using (rc `config/paths`), from any thread.
pub fn cache_dir_at(port: u16) -> Option<String> {
    rc_at_timeout(
        port,
        "config/paths",
        serde_json::json!({}),
        std::time::Duration::from_secs(10),
    )
    .ok()?
    .get("cache")?
    .as_str()
    .map(str::to_string)
}

pub fn list_mounts(port: u16) -> Result<Vec<Mount>> {
    let reply = rc_at(port, "mount/listmounts", serde_json::json!({}))?;
    let arr = reply
        .get("mountPoints")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(arr
        .iter()
        .filter_map(|m| {
            Some(Mount {
                fs: m.get("Fs")?.as_str()?.to_string(),
                mount_point: m.get("MountPoint")?.as_str()?.to_string(),
            })
        })
        .collect())
}

/// Lazily detach any FUSE mount under `root` left over from a previous session. A crash or a
/// force-quit kills the daemon without unmounting, leaving a dead mount the file manager shows as
/// "location cannot be displayed". Call this at startup, where this process has mounted nothing yet,
/// so every mount found under our root is stale and safe to clear. Returns how many it detached.
pub fn clear_orphaned_mounts(root: &Path) -> usize {
    let Some(points) = os_mount_points() else {
        return 0;
    };
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut cleared = 0;
    for p in points {
        if p.starts_with(&root) && lazy_unmount(&p.to_string_lossy()) {
            cleared += 1;
        }
    }
    cleared
}

/// Is `point` actually mounted right now? Single source of truth for the Mounts UI.
///
/// Two earlier approaches each failed one way. Trusting the daemon's `listmounts` over-reports: a
/// busy unmount falls back to a lazy `fusermount -uz` detach, and rclone keeps its `liveMounts`
/// entry until the last handle closes, so a just-unmounted row never flips. Filtering by the raw
/// text of `/proc/self/mounts` under-reports: the daemon echoes the path we passed
/// (`/home/<user>/...`) while the kernel records the symlink-resolved path (`/var/home/<user>/...`
/// on Fedora Atomic / Bazzite), so a live mount string-mismatches and shows as unmounted.
///
/// This asks the OS what is mounted (`os_mount_points`, hang-safe: it reads the kernel's mount
/// table as data, never stat-ing a possibly-wedged mount) and compares by canonical path, resolving
/// symlinks on our side to match the kernel's. On a platform with no supported mechanism it falls
/// back to the daemon's registry compared as the daemon reports it (today's baseline), so an
/// unsupported OS is never worse than before, never "everything shows unmounted".
pub fn is_mounted(port: u16, point: &Path) -> bool {
    match os_mount_points() {
        Some(kernel) => kernel.contains(&canonical_mountpoint(point)),
        None => list_mounts(port)
            .map(|ms| ms.iter().any(|m| Path::new(&m.mount_point) == point))
            .unwrap_or(false),
    }
}

/// Which of `points` are actually mounted now, keyed by the original path the caller passed (so the
/// UI can test membership against its own `point_for(name)`). Batches `is_mounted` so the mount
/// table is read once per refresh, not once per remote.
pub fn mounted_among(port: u16, points: &[PathBuf]) -> std::collections::HashSet<PathBuf> {
    match os_mount_points() {
        Some(kernel) => points
            .iter()
            .filter(|p| kernel.contains(&canonical_mountpoint(p)))
            .cloned()
            .collect(),
        None => {
            let daemon: std::collections::HashSet<String> = list_mounts(port)
                .unwrap_or_default()
                .into_iter()
                .map(|m| m.mount_point)
                .collect();
            points
                .iter()
                .filter(|p| daemon.contains(p.to_string_lossy().as_ref()))
                .cloned()
                .collect()
        }
    }
}

/// Canonicalize a mount point without ever stat-ing the mount itself: resolve symlinks on the
/// **parent** directory (a normal dir) and rejoin the leaf. This fixes the `/home -> /var/home`
/// style mismatch while staying hang-safe, because a wedged FUSE mount (this project has a known
/// Internxt large-dir freeze) must never be the thing that blocks a `realpath`. If the parent
/// cannot be resolved (not created yet), fall back to the path as given.
pub(crate) fn canonical_mountpoint(point: &Path) -> PathBuf {
    match (point.parent(), point.file_name()) {
        (Some(parent), Some(leaf)) => std::fs::canonicalize(parent)
            .map(|cp| cp.join(leaf))
            .unwrap_or_else(|_| point.to_path_buf()),
        _ => point.to_path_buf(),
    }
}

/// The set of mount points the OS actually has right now, each as the kernel reports it (already
/// symlink-resolved). `None` when this platform has no supported mechanism, so callers fall back to
/// the daemon registry rather than to "nothing is mounted".
///
/// Linux reads `/proc/self/mounts` as plain text (no per-mount stat, so a wedged mount cannot hang
/// the check). macOS (`getmntinfo`) and Windows (WinFsp) enumeration land in their own platform
/// slices; the canonical comparison above is already portable, only this enumeration is not.
#[cfg(target_os = "linux")]
pub(crate) fn os_mount_points() -> Option<std::collections::HashSet<PathBuf>> {
    let table = std::fs::read_to_string("/proc/self/mounts").ok()?;
    Some(
        table
            .lines()
            .filter_map(|line| line.split(' ').nth(1).map(unescape_mount_field))
            .map(PathBuf::from)
            .collect(),
    )
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn os_mount_points() -> Option<std::collections::HashSet<PathBuf>> {
    None
}

/// Decode the octal escapes the kernel uses in `/proc/self/mounts` fields (`\040` space, `\011`
/// tab, `\012` newline, `\134` backslash), so a mount point with a space compares equal to the
/// path we hand rclone.
#[cfg(target_os = "linux")]
fn unescape_mount_field(field: &str) -> String {
    if !field.contains('\\') {
        return field.to_string();
    }
    // Decode at the BYTE level, then interpret the result as UTF-8. Pushing each byte `as char`
    // would mangle a multi-byte UTF-8 path (a continuation byte becomes a Latin-1 codepoint); here a
    // path with both an escape and a non-ASCII component round-trips correctly.
    let bytes = field.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            if let Ok(code) = u8::from_str_radix(&field[i + 1..i + 4], 8) {
                out.push(code);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Which way a transfer is going, so the UI can show a directionally-correct icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Local to cloud (uploading).
    Upload,
    /// Cloud to local (downloading).
    Download,
    /// Remote to remote, or local to local: neither clearly up nor down.
    Sideways,
}

/// True when an rclone fs string names a remote (`name:...`) rather than a local path. A local fs on
/// Linux is an absolute/relative path (`/home/me`, `./x`); a remote has a `name:` prefix, so a colon
/// appears in the first path segment and the string does not start with `/`.
fn fs_is_remote(fs: &str) -> bool {
    // An on-the-fly local backend (`:local:/path` or `:local{x}:/path`, how rclone names a mount's VFS
    // cache) is local disk, not a cloud.
    if is_onthefly_local(fs) {
        return false;
    }
    !fs.starts_with('/') && fs.split('/').next().is_some_and(|seg| seg.contains(':'))
}

fn is_onthefly_local(fs: &str) -> bool {
    fs.starts_with(":local:") || fs.starts_with(":local{")
}

/// One file currently being transferred, from `core/stats`'s `transferring` array.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Transfer {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub bytes: i64,
    #[serde(default)]
    pub size: i64,
    /// Percent complete, 0..100.
    #[serde(default)]
    pub percentage: f64,
    /// Bytes per second.
    #[serde(default)]
    pub speed: f64,
    #[serde(default)]
    pub eta: Option<f64>,
    /// The source/destination fs strings rclone reports per transfer, used to derive `direction`.
    #[serde(default, rename = "srcFs")]
    pub src_fs: String,
    #[serde(default, rename = "dstFs")]
    pub dst_fs: String,
}

impl Transfer {
    /// Which way this file is moving, from its source and destination fs. Local to remote is an
    /// upload, remote to local a download, anything else sideways.
    pub fn direction(&self) -> Direction {
        // A mount writing back is always local cache to cloud, even when the cloud is a wrapper
        // remote whose fs string rclone reports as a resolved path.
        if self.is_mount_upload() {
            return Direction::Upload;
        }
        match (fs_is_remote(&self.src_fs), fs_is_remote(&self.dst_fs)) {
            (false, true) => Direction::Upload,
            (true, false) => Direction::Download,
            _ => Direction::Sideways,
        }
    }

    /// A file saved into a mounted folder, now being written back from the mount's local cache to
    /// the cloud (rclone reports its source as the VFS cache: `:local{..}:<cache dir>/vfs/...`).
    pub fn is_mount_upload(&self) -> bool {
        is_onthefly_local(&self.src_fs) && self.src_fs.contains("/vfs/")
    }
}

/// A live snapshot of what the engine is moving right now, for the Activity view.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Activity {
    /// Total throughput, bytes per second.
    #[serde(default)]
    pub speed: f64,
    #[serde(default, rename = "transferring")]
    pub transfers: Vec<Transfer>,
}

/// The engine's current activity (what is transferring now), from the daemon on `port`.
/// Missing or empty stats read as idle.
pub fn activity(port: u16) -> Activity {
    rc_at(port, "core/stats", serde_json::json!({}))
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Like `activity`, but a failed or unreadable reply is an error rather than "idle", so a caller that
/// tracks progress over time can skip the sample instead of seeing every file vanish.
pub fn try_activity(port: u16) -> anyhow::Result<Activity> {
    let v = rc_at(port, "core/stats", serde_json::json!({}))?;
    Ok(serde_json::from_value(v)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{Endpoint, Job, Schedule, SyncMode};

    #[test]
    fn list_request_skips_slow_metadata() {
        // Exactly what rc_at serializes onto the wire (params.to_string()).
        let wire = list_request("remote:", "sub").to_string();
        assert!(wire.contains("dirsOnly"), "wire: {wire}");
        assert!(wire.contains("noModTime"), "wire: {wire}");
        assert!(wire.contains("noMimeType"), "wire: {wire}");
    }

    #[test]
    fn prepare_mountpoint_creates_and_is_idempotent() {
        let point =
            std::env::temp_dir().join(format!("esp-mp-{}/nested/Internxt", std::process::id()));
        let point = point.to_string_lossy().into_owned();
        // Creates the full path, and a second call on the now-existing empty dir still succeeds
        // (the common re-mount case must not error the way the old create_dir_all did on a stale mount).
        prepare_mountpoint(&point).expect("first prepare");
        assert!(std::path::Path::new(&point).is_dir());
        prepare_mountpoint(&point).expect("idempotent prepare");
        let _ = std::fs::remove_dir_all(std::path::Path::new(&point).parent().unwrap());
    }

    #[test]
    fn transfer_direction_from_src_and_dst() {
        let t = |src: &str, dst: &str| Transfer {
            src_fs: src.into(),
            dst_fs: dst.into(),
            ..Default::default()
        };
        // Local source, remote destination = upload (files going up to a cloud).
        assert_eq!(
            t("/home/me/Movies", "internxt:Movies").direction(),
            Direction::Upload
        );
        // Remote source, local destination = download.
        assert_eq!(
            t("internxt:Movies", "/home/me/Movies").direction(),
            Direction::Download
        );
        // Remote to remote, and local to local, are sideways.
        assert_eq!(t("gdrive:x", "internxt:x").direction(), Direction::Sideways);
        assert_eq!(t("/a", "/b").direction(), Direction::Sideways);
    }

    #[test]
    fn mount_write_back_reads_as_an_upload() {
        // Captured from rclone 1.76.0 core/stats while a mount wrote a file back.
        let wb = Transfer {
            src_fs: ":local{8un-i}:/home/me/.cache/rclone/vfs/Internxt".into(),
            dst_fs: "Internxt:".into(),
            ..Default::default()
        };
        assert_eq!(wb.direction(), Direction::Upload);
        assert!(wb.is_mount_upload());
        let plain = Transfer {
            src_fs: "/home/me/Movies".into(),
            dst_fs: "Internxt:Movies".into(),
            ..Default::default()
        };
        assert!(!plain.is_mount_upload());
        assert!(fs_is_remote("remote:path") && !fs_is_remote("/home/x"));
        assert!(!fs_is_remote(":local:/tmp/x"));
    }

    #[test]
    fn canonical_mountpoint_resolves_symlinked_parent() {
        // The reverted regression: `/home -> /var/home` made the daemon path and the kernel path
        // differ. canonical_mountpoint must resolve the parent symlink so both sides match, while a
        // missing parent falls back to the path as given.
        let base = std::env::temp_dir().join(format!("esp-canon-{}", std::process::id()));
        let real = base.join("real");
        let link = base.join("link");
        // The leaf's parent must exist for canonicalize to resolve it, so create real/Oortery and
        // the link that stands in for `/home -> /var/home`.
        std::fs::create_dir_all(real.join("Oortery")).expect("mk real/Oortery");
        let _ = std::fs::remove_file(&link);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        // A point under the symlink resolves to the real path (parent symlink resolved, leaf kept).
        let got = canonical_mountpoint(&link.join("Oortery").join("r2"));
        let want = std::fs::canonicalize(&real)
            .unwrap()
            .join("Oortery")
            .join("r2");
        assert_eq!(
            got, want,
            "symlinked parent should resolve to the real path"
        );

        // A path whose parent does not exist falls back to itself, never panics.
        let missing = base.join("nope").join("leaf");
        assert_eq!(canonical_mountpoint(&missing), missing);

        let _ = std::fs::remove_dir_all(&base);
    }

    // Behavior lock for the Mounts page: a real local FUSE mount made through a symlinked parent must
    // read as MOUNTED (the reverted regression showed it as unmounted), and after a busy unmount that
    // falls back to a lazy detach it must read as UNMOUNTED (the original bug kept it showing mounted).
    // Gated on rclone + a working FUSE mount; skips (does not fail) where either is unavailable.
    #[test]
    fn mount_state_tracks_reality_through_symlink_and_busy_unmount() {
        if crate::rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        let base = std::env::temp_dir().join(format!("esp-mountstate-{}", std::process::id()));
        let src = base.join("src");
        let realhome = base.join("realhome");
        let link = base.join("home"); // link -> realhome, mimics /home -> /var/home
        std::fs::create_dir_all(&src).expect("mk src");
        std::fs::write(src.join("a.txt"), b"hello").expect("seed file");
        std::fs::create_dir_all(&realhome).expect("mk realhome");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&realhome, &link).expect("symlink");
        let point = link.join("Oortery").join("r2"); // the symlinked mount path the UI would use

        let rcd = match Rcd::start() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("rcd did not start ({e}); skipping");
                let _ = std::fs::remove_dir_all(&base);
                return;
            }
        };
        let point_s = point.to_string_lossy().into_owned();
        if let Err(e) = mount(rcd.port(), src.to_string_lossy().as_ref(), &point_s) {
            eprintln!("local FUSE mount unavailable ({e}); skipping");
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        // Give the kernel a moment to register the mount.
        std::thread::sleep(Duration::from_millis(400));

        // LOCK 1: a live mount through a symlinked parent reads as mounted.
        assert!(
            is_mounted(rcd.port(), &point),
            "live mount through a symlinked parent must read as MOUNTED"
        );

        // Hold a handle open so the clean unmount fails busy and unmount() takes the lazy path.
        let busy = std::fs::File::open(point.join("a.txt")).expect("open to hold busy");
        let _ = unmount(rcd.port(), &point_s);
        drop(busy);
        std::thread::sleep(Duration::from_millis(400));

        // LOCK 2: after the lazy detach the kernel has dropped it, so it reads as unmounted even
        // though the daemon's listmounts may still carry a stale entry.
        assert!(
            !is_mounted(rcd.port(), &point),
            "after a busy (lazy) unmount the mount must read as UNMOUNTED"
        );

        let _ = lazy_unmount(&point_s);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn refresh_vfs_warms_a_mounts_cache() {
        if crate::rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        let base = std::env::temp_dir().join(format!("esp-prewarm-{}", std::process::id()));
        let src = base.join("src");
        std::fs::create_dir_all(src.join("Movies")).unwrap();
        for i in 0..20 {
            std::fs::write(src.join("Movies").join(format!("m{i}.txt")), b"x").unwrap();
        }
        let point = base.join("mnt");
        let rcd = match Rcd::start() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("rcd did not start ({e}); skipping");
                let _ = std::fs::remove_dir_all(&base);
                return;
            }
        };
        let fs = src.to_string_lossy().into_owned();
        if mount(rcd.port(), &fs, &point.to_string_lossy()).is_err() {
            eprintln!("local FUSE mount unavailable; skipping");
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
        std::thread::sleep(Duration::from_millis(300));
        // The pre-warm call succeeds and populates the metadata cache.
        refresh_vfs(rcd.port(), &fs, "").expect("refresh_vfs");
        let stats = rcd
            .rc("vfs/stats", serde_json::json!({ "fs": fs }))
            .unwrap_or_default();
        let files = stats
            .get("metadataCache")
            .and_then(|m| m.get("files"))
            .and_then(|f| f.as_i64())
            .unwrap_or(0);
        assert!(
            files >= 20,
            "pre-warm should cache the folder listing, got {files} files"
        );
        let _ = lazy_unmount(&point.to_string_lossy());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stop_group_halts_a_running_upload() {
        if crate::rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        let base = std::env::temp_dir().join(format!("esp-stopgrp-{}", std::process::id()));
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        // ~15 MB so that, throttled hard, a natural finish would take ~2 minutes; we will stop it in
        // seconds and prove it halted well before then.
        for i in 0..30 {
            std::fs::write(src.join(format!("f{i}.bin")), vec![7u8; 512 * 1024]).unwrap();
        }
        let rcd = match Rcd::start() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("rcd did not start ({e}); skipping");
                let _ = std::fs::remove_dir_all(&base);
                return;
            }
        };
        let _ = rcd.rc("core/bwlimit", serde_json::json!({ "rate": "128k" }));
        let job = Job {
            id: "t".into(),
            name: "t".into(),
            src: Endpoint {
                remote: None,
                path: src.to_string_lossy().into_owned(),
            },
            dst: Endpoint {
                remote: None,
                path: dst.to_string_lossy().into_owned(),
            },
            mode: SyncMode::Copy,
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
        };
        let group = "esp/test/1";
        let jobid = rcd.start_job(&job, group).expect("start job");
        // Wait until it is actually moving bytes.
        for _ in 0..40 {
            if rcd.job_stats(group).bytes > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let start = Instant::now();
        stop_group(rcd.port(), group).expect("stop_group");
        // It should finish (because it was stopped) far faster than the ~2 min natural time.
        let mut finished = false;
        for _ in 0..60 {
            if rcd.job_status(jobid).map(|s| s.finished).unwrap_or(false) {
                finished = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            finished && start.elapsed() < Duration::from_secs(15),
            "stop_group should halt the upload within seconds (elapsed {:?})",
            start.elapsed()
        );
        let _ = rcd.rc("core/bwlimit", serde_json::json!({ "rate": "off" }));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn daemon_requires_auth() {
        if crate::rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        let rcd = Rcd::start().expect("start rcd");
        // The engine's own calls carry the session credential and work.
        assert!(rcd.rc("rc/noop", serde_json::json!({})).is_ok());
        // A bare client with NO credential is rejected: the hole --rc-no-auth left open is closed.
        let url = format!("http://127.0.0.1:{}/", rcd.port());
        let out = Command::new("rclone")
            .args(["rc", "--url", &url, "rc/noop"])
            .env_remove("RCLONE_RC_USER")
            .env_remove("RCLONE_RC_PASS")
            .output()
            .expect("run rclone rc");
        assert!(
            !out.status.success(),
            "an unauthenticated rc call must be rejected"
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("401") || err.contains("Unauthorized"),
            "expected a 401, got: {err}"
        );
    }

    #[test]
    fn list_dirs_browses_local_tree() {
        if crate::rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        let base = std::env::temp_dir().join(format!("esp-browse-{}", std::process::id()));
        std::fs::create_dir_all(base.join("Photos/2024")).unwrap();
        std::fs::create_dir_all(base.join("Documents")).unwrap();
        std::fs::write(base.join("loose.txt"), b"x").unwrap();

        let rcd = Rcd::start().expect("start rcd");
        let rel = base.to_string_lossy().trim_start_matches('/').to_string();

        let top = list_dirs(rcd.port(), "/", &rel).expect("list top");
        let names: Vec<_> = top.iter().map(|d| d.name.as_str()).collect();
        assert!(names.contains(&"Photos"), "expected Photos, got {names:?}");
        assert!(names.contains(&"Documents"));
        assert!(!names.contains(&"loose.txt"), "files must be excluded");

        let photos = top.iter().find(|d| d.name == "Photos").unwrap();
        let sub = list_dirs(rcd.port(), "/", &photos.path).expect("descend");
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].name, "2024");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mount_lists_and_unmounts() {
        if crate::rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        if !std::path::Path::new("/dev/fuse").exists() {
            eprintln!("no /dev/fuse; skipping");
            return;
        }
        let base = std::env::temp_dir().join(format!("esp-mount-{}", std::process::id()));
        let data = base.join("data");
        let point = base.join("point");
        std::fs::create_dir_all(data.join("sub")).unwrap();
        std::fs::create_dir_all(&point).unwrap();
        std::fs::write(data.join("hello.txt"), b"hi").unwrap();

        let rcd = Rcd::start().expect("start rcd");
        // Mount a local path directly (local backend), so the test needs no remote or config.
        let fs = data.to_string_lossy().into_owned();
        let point_s = point.to_string_lossy().into_owned();
        mount(rcd.port(), &fs, &point_s).expect("mount");

        let mut listed = false;
        let mut visible = false;
        for _ in 0..40 {
            if !listed {
                listed = list_mounts(rcd.port())
                    .map(|ms| ms.iter().any(|m| m.mount_point == point_s))
                    .unwrap_or(false);
            }
            if point.join("hello.txt").exists() {
                visible = true;
            }
            if listed && visible {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(listed, "mount did not appear in listmounts");
        assert!(visible, "mounted content not visible through the mount");

        unmount(rcd.port(), &point_s).expect("unmount");
        // rcd Drop kills the daemon (and its mounts) if anything above panicked.
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_roundtrip_local_to_local() {
        if crate::rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        let base = std::env::temp_dir().join(format!("esp-engine-{}", std::process::id()));
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("hello.txt"), b"hello esp").unwrap();

        let rcd = Rcd::start().expect("start rcd");
        let job = Job {
            id: "t".into(),
            name: "t".into(),
            src: Endpoint::local(src.to_string_lossy().into_owned()),
            dst: Endpoint::local(dst.to_string_lossy().into_owned()),
            mode: SyncMode::Copy,
            schedule: Schedule::Manual,
            last_run: None,
            at: None,
        };
        let group = "esp/test-roundtrip";
        let jobid = rcd.start_job(&job, group).expect("start job");

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let st = rcd.job_status(jobid).expect("job status");
            if st.finished {
                assert!(st.success, "job failed: {}", st.error);
                break;
            }
            assert!(Instant::now() < deadline, "job did not finish in time");
            std::thread::sleep(Duration::from_millis(100));
        }

        assert!(
            dst.join("hello.txt").exists(),
            "file did not copy to destination"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // T4: a daemon started with a log dir writes rclone's own log there; a start that rclone refuses
    // reports rclone's own words (from the stderr capture), and the previous capture is kept.
    #[test]
    fn rcd_logs_to_the_given_dir_and_reports_rclone_start_errors() {
        if crate::rclone_path().is_none() {
            eprintln!("rclone not installed; skipping");
            return;
        }
        let base = std::env::temp_dir().join(format!("esp-rcdlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let logs = base.join("logs");
        let opts = RcdOpts {
            cache_dir: Some(base.join("cache")),
            log_dir: Some(logs.clone()),
            extra_args: Vec::new(),
        };
        let rcd = Rcd::start_with(&opts).expect("rcd with a log dir starts");
        // An rc call on a remote that does not exist: rclone logs the error itself.
        let _ = rc_at(
            rcd.port(),
            "operations/list",
            serde_json::json!({ "fs": "no-such-remote-oortery:", "remote": "" }),
        );
        let paths = rc_at(rcd.port(), "config/paths", serde_json::json!({})).unwrap();
        assert_eq!(
            paths["cache"].as_str(),
            Some(base.join("cache").to_string_lossy().as_ref()),
            "rclone reports the cache dir it was given"
        );
        drop(rcd);
        std::thread::sleep(Duration::from_millis(300));
        let log = std::fs::read_to_string(logs.join("rclone.log")).unwrap_or_default();
        assert!(
            log.contains("no-such-remote-oortery"),
            "rclone's log names the failing remote: {log}"
        );

        // An unknown flag: rclone refuses to start and says why on stderr.
        let bad = base.join("badlogs");
        let refused = RcdOpts {
            cache_dir: None,
            log_dir: Some(bad.clone()),
            extra_args: vec!["--no-such-flag-oortery".into()],
        };
        let err = match Rcd::start_with(&refused) {
            Ok(_) => panic!("rcd must not start with an unknown flag"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("rcd did not start"), "{err}");
        assert!(
            err.contains("no-such-flag-oortery"),
            "the message carries rclone's own words: {err}"
        );
        // A second start keeps the first capture as rclone.stderr.1.
        let _ = Rcd::start_with(&refused);
        assert!(bad.join("rclone.stderr.1").exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
