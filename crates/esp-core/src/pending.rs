//! What a mounted folder still has to send to the cloud, so the app can tell the truth before it
//! quits and when it starts.
//!
//! A file saved into a mount is written to rclone's local VFS cache and uploaded in the background
//! (write-back). rclone keeps that queue only while the daemon runs: unmounting or stopping it
//! CANCELS in-flight uploads, and the file starts over from zero next time (verified against rclone
//! 1.76.0, see openspec/changes/mount-pending-uploads/research.md). So before quitting we ask rclone's
//! own queue (`vfs/queue`) and the kernel (open writers), and we never read "could not check" as
//! "nothing pending".

use crate::engine::{canonical_mountpoint, rc_at_timeout};
use anyhow::Result;
use std::path::Path;
use std::time::Duration;

/// How long one rc check may take before the mount counts as "could not check".
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(3);

/// One file waiting in a mount's upload queue, from `vfs/queue`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedFile {
    pub name: String,
    pub size: i64,
    pub uploading: bool,
    /// Upload attempts so far; above 1 means it failed and is being retried.
    pub tries: i64,
}

/// Parse a `vfs/queue` reply. A null reply (cache mode off) or a missing queue is empty.
pub fn parse_queue(v: &serde_json::Value) -> Vec<QueuedFile> {
    v.get("queue")
        .and_then(|q| q.as_array())
        .map(|items| {
            items
                .iter()
                .map(|i| QueuedFile {
                    name: i
                        .get("name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    size: i.get("size").and_then(|x| x.as_i64()).unwrap_or(0),
                    uploading: i
                        .get("uploading")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false),
                    tries: i.get("tries").and_then(|x| x.as_i64()).unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The display name of a mount: the folder it is mounted at (Oortery mounts at `~/Oortery/<name>`).
/// Never parsed from rclone's fs string, which is a resolved path for alias and wrapper remotes.
pub fn mount_name(mount_point: &str) -> String {
    Path::new(mount_point)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| mount_point.to_string())
}

/// What one mount still has to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountState {
    pub mount_point: String,
    /// The fs string rclone reports for the mount (the key `vfs/queue` takes).
    pub fs: String,
    pub name: String,
    pub queued: Vec<QueuedFile>,
    /// Files open for writing inside the mount right now (still being copied in).
    pub writers: usize,
}

impl MountState {
    pub fn is_idle(&self) -> bool {
        self.queued.is_empty() && self.writers == 0
    }
    pub fn bytes(&self) -> i64 {
        self.queued.iter().map(|f| f.size.max(0)).sum()
    }
    pub fn retrying(&self) -> usize {
        self.queued.iter().filter(|f| f.tries > 1).count()
    }
}

/// The result of checking one mount. `Unknown` is never treated as idle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MountCheck {
    Known(MountState),
    Unknown {
        mount_point: String,
        name: String,
        why: String,
    },
}

impl MountCheck {
    pub fn name(&self) -> &str {
        match self {
            MountCheck::Known(s) => &s.name,
            MountCheck::Unknown { name, .. } => name,
        }
    }
    pub fn mount_point(&self) -> &str {
        match self {
            MountCheck::Known(s) => &s.mount_point,
            MountCheck::Unknown { mount_point, .. } => mount_point,
        }
    }
    /// True only when we KNOW nothing is pending here.
    pub fn is_idle(&self) -> bool {
        matches!(self, MountCheck::Known(s) if s.is_idle())
    }
}

/// Check every live mount of the daemon on `port`. Blocking (several rc calls); call off the UI
/// thread. `Err` only when the daemon itself cannot be reached; a mount that cannot be checked comes
/// back as `MountCheck::Unknown`.
pub fn check_mounts(port: u16) -> Result<Vec<MountCheck>> {
    let mounts = list_mounts_timeout(port)?;
    Ok(mounts
        .into_iter()
        .map(|(fs, point)| check_one(port, &fs, &point))
        .collect())
}

/// Check just the mount at `mount_point` (used right after it comes up). `None` when the daemon does
/// not list it.
pub fn check_mount(port: u16, mount_point: &str) -> Option<MountCheck> {
    let mounts = list_mounts_timeout(port).ok()?;
    let (fs, point) = mounts
        .into_iter()
        .find(|(_, p)| same_point(p, mount_point))?;
    Some(check_one(port, &fs, &point))
}

fn list_mounts_timeout(port: u16) -> Result<Vec<(String, String)>> {
    let reply = rc_at_timeout(
        port,
        "mount/listmounts",
        serde_json::json!({}),
        CHECK_TIMEOUT,
    )?;
    Ok(reply
        .get("mountPoints")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|m| {
            Some((
                m.get("Fs")?.as_str()?.to_string(),
                m.get("MountPoint")?.as_str()?.to_string(),
            ))
        })
        .collect())
}

fn check_one(port: u16, fs: &str, point: &str) -> MountCheck {
    let name = mount_name(point);
    let unknown = |why: String| MountCheck::Unknown {
        mount_point: point.to_string(),
        name: name.clone(),
        why,
    };
    let (queued, stats) = match ask_vfs(port, fs) {
        Ok(v) => v,
        Err(e) => return unknown(e.to_string()),
    };
    // A mount with its cache on must report it; failed uploads with an empty queue are not "idle".
    if stats.cache_mode > 0 {
        match &stats.disk {
            None => return unknown("rclone did not report its upload cache".into()),
            Some(d) if queued.is_empty() && d.errored > 0 => {
                return unknown(format!(
                    "rclone reports {} files that failed to upload",
                    d.errored
                ))
            }
            _ => {}
        }
    }
    MountCheck::Known(MountState {
        mount_point: point.to_string(),
        fs: fs.to_string(),
        name,
        queued,
        writers: open_writers(Path::new(point)),
    })
}

/// How many files under `mount_point` some process has open for writing right now. Reads the
/// kernel's tables (`/proc/<pid>/fd` links and `fdinfo` flags), never the mount itself, so a wedged
/// mount cannot hang it. rclone exposes no rc call for this (`vfs/stats` "inUse" is a reference
/// count, not writers). Only processes this user can inspect are seen, which covers a desktop copy.
#[cfg(target_os = "linux")]
pub fn open_writers(mount_point: &Path) -> usize {
    let root = canonical_mountpoint(mount_point);
    let raw = mount_point.to_path_buf();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return 0;
    };
    let mut count = 0;
    for p in procs.flatten() {
        let pid = p.file_name();
        if !pid.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let fd_dir = p.path().join("fd");
        let Ok(fds) = std::fs::read_dir(&fd_dir) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            if !(target.starts_with(&root) || target.starts_with(&raw)) || target == root {
                continue;
            }
            let info = p.path().join("fdinfo").join(fd.file_name());
            if std::fs::read_to_string(info)
                .ok()
                .as_deref()
                .and_then(fdinfo_flags)
                .is_some_and(opened_for_write)
            {
                count += 1;
            }
        }
    }
    count
}

#[cfg(not(target_os = "linux"))]
pub fn open_writers(_mount_point: &Path) -> usize {
    0
}

/// The octal `flags:` field of a `/proc/<pid>/fdinfo/<fd>` file.
fn fdinfo_flags(info: &str) -> Option<u32> {
    info.lines()
        .find_map(|l| l.strip_prefix("flags:"))
        .and_then(|v| u32::from_str_radix(v.trim(), 8).ok())
}

/// O_WRONLY (1) or O_RDWR (2) in the access-mode bits.
fn opened_for_write(flags: u32) -> bool {
    matches!(flags & 0o3, 1 | 2)
}

/// Everything still in progress, for the quit dialog and the launch notice.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PendingWork {
    pub mounts: Vec<MountCheck>,
    /// Syncs and backups running right now.
    pub running_jobs: usize,
}

impl PendingWork {
    pub fn is_empty(&self) -> bool {
        self.running_jobs == 0 && self.mounts.iter().all(|m| m.is_idle())
    }

    /// Files waiting to upload across all mounts we could check.
    pub fn queued_files(&self) -> usize {
        self.known().map(|s| s.queued.len()).sum()
    }

    fn known(&self) -> impl Iterator<Item = &MountState> {
        self.mounts.iter().filter_map(|m| match m {
            MountCheck::Known(s) => Some(s),
            _ => None,
        })
    }

    /// One plain sentence per thing still going on, in a stable order. `human` formats bytes.
    pub fn lines(&self, human: impl Fn(i64) -> String) -> Vec<String> {
        let mut out = Vec::new();
        for m in &self.mounts {
            match m {
                MountCheck::Known(s) => {
                    if !s.queued.is_empty() {
                        out.push(format!(
                            "{} saved to {} {} not finished uploading ({}).",
                            files(s.queued.len()),
                            s.name,
                            if s.queued.len() == 1 { "has" } else { "have" },
                            human(s.bytes())
                        ));
                    }
                    if s.retrying() > 0 {
                        out.push(format!(
                            "{} to {} {} failing and {} being retried.",
                            uploads(s.retrying()),
                            s.name,
                            if s.retrying() == 1 { "keeps" } else { "keep" },
                            if s.retrying() == 1 { "is" } else { "are" }
                        ));
                    }
                    if s.writers > 0 {
                        out.push(format!(
                            "{} still being copied into {}.",
                            files_verb(s.writers),
                            s.name
                        ));
                    }
                }
                MountCheck::Unknown { name, .. } => {
                    out.push(format!("Could not check uploads to {name}."));
                }
            }
        }
        if self.running_jobs > 0 {
            out.push(format!(
                "{} running; {} where {} left off next time.",
                if self.running_jobs == 1 {
                    "1 sync or backup is".to_string()
                } else {
                    format!("{} syncs or backups are", self.running_jobs)
                },
                if self.running_jobs == 1 {
                    "it picks up"
                } else {
                    "they pick up"
                },
                if self.running_jobs == 1 { "it" } else { "they" }
            ));
        }
        out
    }
}

fn files(n: usize) -> String {
    if n == 1 {
        "1 file".into()
    } else {
        format!("{n} files")
    }
}

fn files_verb(n: usize) -> String {
    if n == 1 {
        "1 file is".into()
    } else {
        format!("{n} files are")
    }
}

fn uploads(n: usize) -> String {
    if n == 1 {
        "1 upload".into()
    } else {
        format!("{n} uploads")
    }
}

/// Mount points, as the kernel and the daemon may each spell them, for matching a check to a row.
pub fn same_point(a: &str, b: &str) -> bool {
    a == b || canonical_mountpoint(Path::new(a)) == canonical_mountpoint(Path::new(b))
}

/// What rclone's `vfs/stats` says about one VFS's disk cache.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VfsStats {
    /// rclone's CacheMode as a number: 0 off, 1 minimal, 2 writes, 3 full.
    pub cache_mode: i64,
    /// The `diskCache` block, present only when the cache is on.
    pub disk: Option<DiskCache>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiskCache {
    pub path: Option<String>,
    pub files: i64,
    pub queued: i64,
    pub in_progress: i64,
    pub errored: i64,
}

/// Parse a `vfs/stats` reply. CacheMode may arrive as a number or a name.
pub fn parse_stats(v: &serde_json::Value) -> VfsStats {
    let mode = v.get("opt").and_then(|o| o.get("CacheMode"));
    let cache_mode = match mode {
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => match s.as_str() {
            "minimal" => 1,
            "writes" => 2,
            "full" => 3,
            _ => 0,
        },
        _ => 0,
    };
    let disk = v.get("diskCache").map(|d| {
        let n = |k: &str| d.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
        DiskCache {
            path: d.get("path").and_then(|x| x.as_str()).map(str::to_string),
            files: n("files"),
            queued: n("uploadsQueued"),
            in_progress: n("uploadsInProgress"),
            errored: n("erroredFiles"),
        }
    });
    VfsStats { cache_mode, disk }
}

/// One remote's upload state, as rclone reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    Clear,
    Waiting {
        files: usize,
        bytes: i64,
        writers: usize,
        uploading: usize,
        errored: i64,
    },
    Unknown {
        why: String,
    },
}

impl Pending {
    pub fn is_clear(&self) -> bool {
        matches!(self, Pending::Clear)
    }

    /// The ledger observation this answer makes (`cache_path` as rclone reported it).
    pub fn observation(&self, cache_path: Option<String>) -> crate::ledger::Observation {
        use crate::ledger::Observation;
        match self {
            Pending::Clear => Observation::Drained { cache_path },
            Pending::Waiting { files, bytes, .. } => Observation::Waiting {
                files: *files,
                bytes: *bytes,
                cache_path,
            },
            Pending::Unknown { why } => Observation::Unknown { why: why.clone() },
        }
    }
}

/// Decide from rclone's own answers. `cache_expected`: this check REQUIRES a cache (a serve-check,
/// whose whole point is reloading the cache); a live mount whose cache is off is judged by writers
/// alone, because a cache-off VFS writes straight through and has no upload queue.
pub fn judge(
    queue: &[QueuedFile],
    stats: &VfsStats,
    writers: usize,
    cache_expected: bool,
) -> Pending {
    if stats.cache_mode == 0 {
        if cache_expected {
            return Pending::Unknown {
                why: "rclone opened this folder without its upload cache".into(),
            };
        }
        return if writers == 0 {
            Pending::Clear
        } else {
            Pending::Waiting {
                files: 0,
                bytes: 0,
                writers,
                uploading: 0,
                errored: 0,
            }
        };
    }
    let Some(d) = &stats.disk else {
        return Pending::Unknown {
            why: "rclone did not report its upload cache".into(),
        };
    };
    if queue.is_empty() && d.queued == 0 && d.in_progress == 0 && d.errored == 0 && writers == 0 {
        return Pending::Clear;
    }
    Pending::Waiting {
        files: queue.len().max((d.queued + d.in_progress).max(0) as usize),
        bytes: queue.iter().map(|f| f.size.max(0)).sum(),
        writers,
        uploading: queue.iter().filter(|f| f.uploading).count(),
        errored: d.errored,
    }
}

/// Ask rclone about the VFS for `fs` that is already open (a mount or a serve): queue and stats.
pub fn ask_vfs(port: u16, fs: &str) -> Result<(Vec<QueuedFile>, VfsStats)> {
    let q = rc_at_timeout(
        port,
        "vfs/queue",
        serde_json::json!({ "fs": fs }),
        CHECK_TIMEOUT,
    )?;
    let st = rc_at_timeout(
        port,
        "vfs/stats",
        serde_json::json!({ "fs": fs }),
        CHECK_TIMEOUT,
    )?;
    Ok((parse_queue(&q), parse_stats(&st)))
}

/// The open VFSes, as rclone lists them (`vfs/list`).
pub fn list_vfses(port: u16) -> Result<Vec<String>> {
    let v = rc_at_timeout(port, "vfs/list", serde_json::json!({}), CHECK_TIMEOUT)?;
    Ok(v.get("vfses")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

/// The running servers (`serve/list`): (id, fs).
pub fn list_serves(port: u16) -> Result<Vec<(String, String)>> {
    let v = rc_at_timeout(port, "serve/list", serde_json::json!({}), CHECK_TIMEOUT)?;
    Ok(v.get("list")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| {
                    Some((
                        s.get("id")?.as_str()?.to_string(),
                        s.get("params")?.get("fs")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default())
}

/// rclone 1.76.0 fixed a serve/start failure that leaked a VFS hold (1.75.1 panics); serve-checks need
/// it.
pub const SERVE_CHECK_SINCE: (u32, u32, u32) = (1, 76, 0);

/// The vfsOpt a VFS for `fs` gets: exactly what a mount of it would get, so a serve-check and a mount
/// share one VFS (rclone reuses a VFS for the same fs and equal options). Returns the options and
/// whether that tuning has a cache.
pub fn vfs_opt_for(port: u16, fs: &str) -> Result<(serde_json::Value, bool)> {
    let backend = crate::tuning::backend_of_checked(port, crate::engine::remote_of(fs))?;
    let tuning = crate::tuning::mount_tuning_for(&backend);
    Ok((tuning.as_rc_params().0, tuning.cache_mode.is_some()))
}

/// The result of a serve-check: rclone's answer, the server left running (when uploads are waiting
/// and `keep_if_waiting`), and the cache path rclone reported.
#[derive(Clone, Debug)]
pub struct ServeCheck {
    pub pending: Pending,
    pub serve_id: Option<String>,
    pub cache_path: Option<String>,
}

/// How long a serve/start may take: opening the remote can mean a login.
const SERVE_START_TIMEOUT: Duration = Duration::from_secs(60);

/// Check `fs` for uploads waiting in rclone's cache WITHOUT a mount: rclone's own `serve/start` opens
/// a VFS for it (which reloads the cache and re-queues anything unsent, rclone's documented contract),
/// on a private unix socket; then vfs/queue and vfs/stats answer. If something is waiting and
/// `keep_if_waiting`, the server stays up so rclone finishes those uploads; otherwise it is stopped.
/// When a VFS for `fs` is already open (a mount), that one is asked instead.
pub fn serve_check(port: u16, fs: &str, keep_if_waiting: bool) -> ServeCheck {
    let unknown = |why: String| ServeCheck {
        pending: Pending::Unknown { why },
        serve_id: None,
        cache_path: None,
    };
    if !crate::rclonelog::installed_version().is_some_and(|v| v >= SERVE_CHECK_SINCE) {
        return unknown(
            "this rclone is too old to check without mounting (1.76.0 or newer)".into(),
        );
    }
    let (mut vfs_opt, cache_on) = match vfs_opt_for(port, fs) {
        Ok(v) => v,
        Err(e) => return unknown(format!("{e:#}")),
    };
    if !cache_on {
        // A no-cache remote: open it with a cache so anything left by an earlier cached mount reloads.
        vfs_opt = serde_json::json!({ "CacheMode": "writes" });
    }
    // Already open (mounted, or a serve still finishing): ask that VFS. rclone's lookup (vfs/rc.go
    // getVFS) says "no VFS found" when none is open, and "more than one VFS active" when two VFSes share
    // the name: never open a third on the same cache then.
    // When rclone lists no VFS at all there is nothing to ask (and no "no VFS found" line in its log).
    let none_open = list_vfses(port).is_ok_and(|v| v.is_empty());
    match if none_open {
        Err(anyhow::anyhow!("no VFS found"))
    } else {
        ask_vfs(port, fs)
    } {
        Ok((queue, stats)) => {
            let cache_path = stats.disk.as_ref().and_then(|d| d.path.clone());
            return ServeCheck {
                pending: judge(&queue, &stats, 0, cache_on),
                serve_id: None,
                cache_path,
            };
        }
        Err(e) if !format!("{e:#}").contains("no VFS found") => {
            return unknown(format!("{e:#}"));
        }
        Err(_) => {}
    }
    let dir = match crate::cachedir::run_dir() {
        Ok(d) => d,
        Err(e) => return unknown(format!("{e:#}")),
    };
    let Some(sock) = crate::cachedir::socket_path(&dir) else {
        return unknown(format!(
            "the folder {} has too long a path for a socket",
            dir.display()
        ));
    };
    let started = rc_at_timeout(
        port,
        "serve/start",
        serde_json::json!({
            "type": "http",
            "fs": fs,
            "addr": format!("unix://{}", sock.display()),
            "vfsOpt": vfs_opt,
        }),
        SERVE_START_TIMEOUT,
    );
    let id = match started {
        Ok(v) => match v.get("id").and_then(|x| x.as_str()) {
            Some(id) => id.to_string(),
            None => return unknown("rclone did not say which server it started".into()),
        },
        Err(e) => return unknown(format!("{e:#}")),
    };
    let (pending, cache_path) = match ask_vfs(port, fs) {
        Ok((queue, stats)) => {
            let path = stats.disk.as_ref().and_then(|d| d.path.clone());
            (judge(&queue, &stats, 0, true), path)
        }
        Err(e) => (
            Pending::Unknown {
                why: format!("{e:#}"),
            },
            None,
        ),
    };
    let keep = keep_if_waiting && matches!(pending, Pending::Waiting { .. });
    if !keep {
        let _ = stop_serve(port, &id);
    }
    ServeCheck {
        pending,
        serve_id: keep.then_some(id),
        cache_path,
    }
}

/// Free a remote's cache the way rclone frees caches: a short-lived serve of `fs` with the remote's own
/// tuning but a one-second CacheMaxAge and poll interval, so rclone's cleaner evicts everything it may
/// (RemoveNotInUse never evicts unsent or open files). Waits until vfs/stats reports no files or 30 s,
/// then re-reads the upload counters (all must be zero) and stops the server. Call only when no other
/// VFS for this remote is open. Oortery removes no cache files itself.
pub fn evict_cache(port: u16, fs: &str) -> Result<()> {
    let (mut vfs_opt, cache_on) = vfs_opt_for(port, fs)?;
    if !cache_on {
        return Ok(());
    }
    if let Some(o) = vfs_opt.as_object_mut() {
        o.insert("CacheMaxAge".into(), "1s".into());
        o.insert("CachePollInterval".into(), "1s".into());
    }
    let dir = crate::cachedir::run_dir()?;
    let sock = crate::cachedir::socket_path(&dir).ok_or_else(|| {
        anyhow::anyhow!(
            "the folder {} has too long a path for a socket",
            dir.display()
        )
    })?;
    let v = rc_at_timeout(
        port,
        "serve/start",
        serde_json::json!({
            "type": "http",
            "fs": fs,
            "addr": format!("unix://{}", sock.display()),
            "vfsOpt": vfs_opt,
        }),
        SERVE_START_TIMEOUT,
    )?;
    let id = v
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or_else(|| anyhow::anyhow!("rclone did not say which server it started"))?
        .to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let outcome = loop {
        match ask_vfs(port, fs) {
            Ok((queue, stats)) => {
                let d = stats.disk.clone().unwrap_or_default();
                let busy = !queue.is_empty() || d.queued > 0 || d.in_progress > 0 || d.errored > 0;
                if busy {
                    break Err(anyhow::anyhow!("uploads appeared while freeing the cache"));
                }
                if d.files == 0 || std::time::Instant::now() > deadline {
                    break Ok(());
                }
            }
            Err(e) => break Err(e),
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let _ = stop_serve(port, &id);
    outcome
}

/// Stop a server started by `serve_check` (rclone's `serve/stop`).
pub fn stop_serve(port: u16, id: &str) -> Result<()> {
    rc_at_timeout(
        port,
        "serve/stop",
        serde_json::json!({ "id": id }),
        CHECK_TIMEOUT,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rclone's vfs/stats with the cache on: CacheMode as rclone sends it (a number) and diskCache.
    fn stats(mode: serde_json::Value, disk: Option<(i64, i64, i64)>) -> VfsStats {
        let mut v = serde_json::json!({ "opt": { "CacheMode": mode } });
        if let Some((q, p, e)) = disk {
            v["diskCache"] = serde_json::json!({
                "path": "/c/vfs/x", "pathMeta": "/c/vfsMeta/x", "files": 3,
                "uploadsQueued": q, "uploadsInProgress": p, "erroredFiles": e,
            });
        }
        parse_stats(&v)
    }

    #[test]
    fn clear_only_with_the_cache_on_reported_and_every_counter_zero() {
        // Cache on, diskCache present, all zero, nothing queued or open: Clear.
        let ok = stats(3.into(), Some((0, 0, 0)));
        assert_eq!(ok.cache_mode, 3);
        assert_eq!(ok.disk.as_ref().unwrap().path.as_deref(), Some("/c/vfs/x"));
        assert_eq!(judge(&[], &ok, 0, true), Pending::Clear);
        // Names work as well as numbers.
        assert_eq!(stats("writes".into(), Some((0, 0, 0))).cache_mode, 2);
        // Any counter above zero: Waiting, never Clear.
        for d in [(1, 0, 0), (0, 1, 0), (0, 0, 1)] {
            let p = judge(&[], &stats(3.into(), Some(d)), 0, true);
            assert!(matches!(p, Pending::Waiting { .. }), "{d:?}: {p:?}");
        }
        let waiting = judge(
            &[QueuedFile {
                name: "a".into(),
                size: 7,
                uploading: true,
                tries: 1,
            }],
            &ok,
            0,
            true,
        );
        assert_eq!(
            waiting,
            Pending::Waiting {
                files: 1,
                bytes: 7,
                writers: 0,
                uploading: 1,
                errored: 0
            }
        );
        assert!(!judge(&[], &ok, 1, true).is_clear(), "an open writer");
        // Cache on but no diskCache block: Unknown.
        assert!(matches!(
            judge(&[], &stats(3.into(), None), 0, true),
            Pending::Unknown { .. }
        ));
        // Cache off: Unknown for a serve-check (it exists to reload the cache), judged by writers for
        // a live cache-off mount. A missing CacheMode counts as off.
        let off = stats(0.into(), None);
        assert!(matches!(judge(&[], &off, 0, true), Pending::Unknown { .. }));
        assert_eq!(judge(&[], &off, 0, false), Pending::Clear);
        assert!(!judge(&[], &off, 2, false).is_clear());
        assert_eq!(parse_stats(&serde_json::json!({})).cache_mode, 0);
    }

    fn human(b: i64) -> String {
        format!("{b} B")
    }

    #[test]
    fn parses_the_captured_queue_reply() {
        // rclone 1.76.0 vfs/queue, captured 2026-12-16 with a 20 MB write-back upload in flight.
        let v = serde_json::json!({"queue":[
            {"delay":1,"expiry":-2.128897313,"id":1,"name":"big.bin","size":20000000,"tries":1,"uploading":true},
            {"delay":5,"expiry":3.0,"id":2,"name":"Movies/a.mkv","size":913,"tries":3,"uploading":false}
        ]});
        assert_eq!(
            parse_queue(&v),
            vec![
                QueuedFile {
                    name: "big.bin".into(),
                    size: 20000000,
                    uploading: true,
                    tries: 1
                },
                QueuedFile {
                    name: "Movies/a.mkv".into(),
                    size: 913,
                    uploading: false,
                    tries: 3
                },
            ]
        );
        assert!(parse_queue(&serde_json::Value::Null).is_empty());
        assert!(parse_queue(&serde_json::json!({"queue": null})).is_empty());
    }

    #[test]
    fn unknown_is_never_idle_and_names_come_from_the_folder() {
        let u = MountCheck::Unknown {
            mount_point: "/home/me/Oortery/Internxt".into(),
            name: mount_name("/home/me/Oortery/Internxt"),
            why: "timed out".into(),
        };
        assert_eq!(u.name(), "Internxt");
        assert!(!u.is_idle());
        let w = PendingWork {
            mounts: vec![u],
            running_jobs: 0,
        };
        assert!(!w.is_empty());
        assert_eq!(w.lines(human), vec!["Could not check uploads to Internxt."]);
    }

    #[test]
    fn summary_lines_cover_every_kind_of_pending_work() {
        let s = MountState {
            mount_point: "/m/Internxt".into(),
            fs: "/resolved/path".into(),
            name: "Internxt".into(),
            queued: vec![
                QueuedFile {
                    name: "a".into(),
                    size: 100,
                    uploading: true,
                    tries: 1,
                },
                QueuedFile {
                    name: "b".into(),
                    size: 50,
                    uploading: false,
                    tries: 4,
                },
            ],
            writers: 1,
        };
        let w = PendingWork {
            mounts: vec![MountCheck::Known(s)],
            running_jobs: 2,
        };
        assert_eq!(w.queued_files(), 2);
        assert_eq!(
            w.lines(human),
            vec![
                "2 files saved to Internxt have not finished uploading (150 B).",
                "1 upload to Internxt keeps failing and is being retried.",
                "1 file is still being copied into Internxt.",
                "2 syncs or backups are running; they pick up where they left off next time.",
            ]
        );
        let idle = PendingWork {
            mounts: vec![MountCheck::Known(MountState {
                mount_point: "/m/x".into(),
                fs: "x:".into(),
                name: "x".into(),
                queued: vec![],
                writers: 0,
            })],
            running_jobs: 0,
        };
        assert!(idle.is_empty() && idle.lines(human).is_empty());
    }

    #[test]
    fn fdinfo_write_modes() {
        assert_eq!(
            fdinfo_flags("pos:\t0\nflags:\t0100001\nmnt_id:\t30\n"),
            Some(0o100001)
        );
        assert!(opened_for_write(0o100001)); // O_WRONLY|O_LARGEFILE
        assert!(opened_for_write(0o2)); // O_RDWR
        assert!(!opened_for_write(0o100000)); // read-only
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_writers_sees_a_file_open_for_write() {
        let dir = std::env::temp_dir().join(format!("oortery-writers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(open_writers(&dir), 0);
        let f = std::fs::File::create(dir.join("x")).unwrap();
        assert_eq!(open_writers(&dir), 1);
        drop(f);
        let _r = std::fs::File::open(dir.join("x")).unwrap();
        assert_eq!(open_writers(&dir), 0, "a reader is not a writer");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
