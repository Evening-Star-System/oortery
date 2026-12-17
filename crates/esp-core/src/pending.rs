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
    match rc_at_timeout(
        port,
        "vfs/queue",
        serde_json::json!({ "fs": fs }),
        CHECK_TIMEOUT,
    ) {
        Ok(v) => MountCheck::Known(MountState {
            mount_point: point.to_string(),
            fs: fs.to_string(),
            name,
            queued: parse_queue(&v),
            writers: open_writers(Path::new(point)),
        }),
        Err(e) => MountCheck::Unknown {
            mount_point: point.to_string(),
            name,
            why: e.to_string(),
        },
    }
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

#[cfg(test)]
mod tests {
    use super::*;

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
