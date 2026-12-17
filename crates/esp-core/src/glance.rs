//! What the app is doing, in one look: the progress of files saved into mounted folders (the one
//! batch whose whole size is known, because the mount's upload queue lists every file not yet in the
//! cloud), and a one-line status built from it for the tray and the Activity page.
//!
//! Honesty rules, each one a test below:
//! - never 100% while a file is still on its way;
//! - a file counts as arrived only when a successful check shows it left the queue after it was seen
//!   moving (a file renamed or deleted before it moved simply leaves the total);
//! - a check that failed changes nothing, and a folder that was unmounted leaves the total;
//! - a file waiting to retry counts zero sent, because its next attempt starts from the beginning.
//!
//! Syncs and backups get no batch figure: rclone lists only the files in flight, not the rest of the
//! job, so any total would be invented.

use crate::engine::Transfer;
use crate::pending::{MountCheck, MountState};
use std::collections::{BTreeSet, HashMap};

/// A mount upload in this sample, matched to its folder, with the bytes confirmed sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Moving {
    pub mount_point: String,
    pub name: String,
    pub done: i64,
}

/// The directory rclone keeps a mount's cache in, relative to the cache root, for a mount fs string
/// such as `Internxt:` or `Internxt:Photos` (rclone vfs/vfscache/cache.go: `vfs/<Name>/<Root>`).
fn cache_suffix(fs: &str) -> String {
    let (name, root) = fs.split_once(':').unwrap_or((fs, ""));
    let root = root.trim_matches('/');
    if root.is_empty() {
        format!("vfs/{name}")
    } else {
        format!("vfs/{name}/{root}")
    }
}

/// The mounted folder a write-back transfer belongs to: the one whose queue holds this file. When two
/// folders queue the same name, the destination fs decides, then the cache directory.
pub fn match_mount<'a>(t: &Transfer, mounts: &'a [MountCheck]) -> Option<&'a MountState> {
    let candidates: Vec<&MountState> = mounts
        .iter()
        .filter_map(|m| match m {
            MountCheck::Known(s) if s.queued.iter().any(|q| q.name == t.name) => Some(s),
            _ => None,
        })
        .collect();
    match candidates.len() {
        0 => None,
        1 => Some(candidates[0]),
        _ => candidates
            .iter()
            .find(|s| s.fs == t.dst_fs)
            .or_else(|| {
                candidates.iter().find(|s| {
                    t.src_fs
                        .trim_end_matches('/')
                        .ends_with(&cache_suffix(&s.fs))
                })
            })
            .copied(),
    }
}

#[derive(Debug, Clone)]
struct Entry {
    folder: String,
    size: i64,
    done: i64,
    /// Seen moving (in core/stats) at least once: only such a file can be counted as arrived.
    moved: bool,
    /// The queue's own flag from the last successful check.
    uploading: bool,
}

/// Progress of everything saved into mounted folders since the queues were last empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Progress {
    pub files_left: usize,
    pub files_done: usize,
    pub bytes_done: i64,
    pub bytes_total: i64,
    /// Whole percent, at most 99 while anything is left; None when a size is unknown or nothing is
    /// left to measure.
    pub percent: Option<u8>,
    /// Display names of the folders with files still on their way.
    pub folders: Vec<String>,
}

/// Follows the mount batch across samples.
#[derive(Debug, Default)]
pub struct Tracker {
    items: HashMap<(String, String), Entry>,
    completed_bytes: i64,
    completed_files: usize,
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take one sample. `check` is a fresh queue check when this sample has one (None between checks);
    /// `moving` are this sample's matched mount uploads; `unmatched` counts mount uploads seen moving
    /// that no queue snapshot holds yet (they keep the batch from resetting under them).
    pub fn observe(
        &mut self,
        check: Option<&[MountCheck]>,
        moving: &[Moving],
        unmatched: usize,
    ) -> Progress {
        if let Some(checks) = check {
            self.apply_check(checks);
        }
        let now: HashMap<(&str, &str), i64> = moving
            .iter()
            .map(|m| ((m.mount_point.as_str(), m.name.as_str()), m.done))
            .collect();
        for ((point, name), e) in self.items.iter_mut() {
            if let Some(&done) = now.get(&(point.as_str(), name.as_str())) {
                e.done = done.clamp(0, e.size.max(0));
                e.moved = true;
            } else if !e.uploading {
                // Waiting (or waiting to retry): the next attempt starts from zero.
                e.done = 0;
            }
            // Otherwise it left core/stats but the queue still says uploading: keep the last figure
            // until the next check settles it.
        }
        if self.items.is_empty() && unmatched == 0 {
            self.completed_bytes = 0;
            self.completed_files = 0;
        }
        self.progress()
    }

    fn apply_check(&mut self, checks: &[MountCheck]) {
        let listed: BTreeSet<&str> = checks.iter().map(|c| c.mount_point()).collect();
        // A folder no longer mounted: its uploads were cancelled, so they leave the batch entirely.
        self.items
            .retain(|(point, _), _| listed.contains(point.as_str()));
        for c in checks {
            let MountCheck::Known(s) = c else {
                // Could not check this folder: leave its files exactly as they were.
                continue;
            };
            let queued: HashMap<&str, &crate::pending::QueuedFile> =
                s.queued.iter().map(|q| (q.name.as_str(), q)).collect();
            let gone: Vec<(String, String)> = self
                .items
                .keys()
                .filter(|(p, n)| *p == s.mount_point && !queued.contains_key(n.as_str()))
                .cloned()
                .collect();
            for key in gone {
                if let Some(e) = self.items.remove(&key) {
                    if e.moved {
                        self.completed_bytes += e.size.max(0);
                        self.completed_files += 1;
                    }
                }
            }
            for q in &s.queued {
                let e = self
                    .items
                    .entry((s.mount_point.clone(), q.name.clone()))
                    .or_insert(Entry {
                        folder: s.name.clone(),
                        size: q.size,
                        done: 0,
                        moved: false,
                        uploading: q.uploading,
                    });
                e.size = q.size;
                e.uploading = q.uploading;
                e.folder = s.name.clone();
            }
        }
    }

    fn progress(&self) -> Progress {
        let files_left = self.items.len();
        let unknown = self.items.values().any(|e| e.size < 0);
        let bytes_total =
            self.completed_bytes + self.items.values().map(|e| e.size.max(0)).sum::<i64>();
        let bytes_done = self.completed_bytes + self.items.values().map(|e| e.done).sum::<i64>();
        let percent = if files_left == 0 || unknown || bytes_total <= 0 {
            None
        } else {
            let p = (bytes_done as i128 * 100 / bytes_total as i128).clamp(0, 99);
            Some(p as u8)
        };
        let folders: BTreeSet<String> = self.items.values().map(|e| e.folder.clone()).collect();
        Progress {
            files_left,
            files_done: self.completed_files,
            bytes_done,
            bytes_total,
            percent,
            folders: folders.into_iter().collect(),
        }
    }
}

/// Everything the one-line status is built from.
#[derive(Debug, Clone, Default)]
pub struct Glance {
    pub batch: Progress,
    /// Transfers that are not part of the mount batch (syncs, backups, mount uploads not yet queued).
    pub other_moving: usize,
    /// Syncs and backups running (they may be listing or checking with nothing moving).
    pub jobs_running: usize,
    /// Files still being copied into a mounted folder, and the folders.
    pub writers: usize,
    pub writer_folders: Vec<String>,
    pub peers_active: bool,
    /// Folders whose upload queue could not be checked.
    pub unchecked: Vec<String>,
    pub engine_running: bool,
}

fn files(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

fn jobs(n: usize) -> String {
    format!(
        "{n} sync{} or backup{} running",
        if n == 1 { "" } else { "s" },
        if n == 1 { "" } else { "s" }
    )
}

fn folders(names: &[String]) -> String {
    match names {
        [one] => one.clone(),
        _ => format!("{} folders", names.len()),
    }
}

/// The headline and the detail line, both always present (so a tray menu keeps a fixed shape).
pub fn summary(g: &Glance, fmt_bytes: fn(i64) -> String) -> (String, String) {
    let b = &g.batch;
    let mut extra: Vec<String> = Vec::new();
    let (headline, mut detail) = if b.files_left > 0 {
        let mut h = format!(
            "Uploading {} to {}",
            files(b.files_left),
            folders(&b.folders)
        );
        if let Some(p) = b.percent {
            h.push_str(&format!(", {p}%"));
        }
        let d = if b.percent.is_some() {
            format!(
                "{} of {} sent",
                fmt_bytes(b.bytes_done),
                fmt_bytes(b.bytes_total)
            )
        } else {
            format!("{} waiting to finish", files(b.files_left))
        };
        if g.writers > 0 {
            extra.push(format!("{} more being copied in", files(g.writers)));
        }
        if g.other_moving > 0 {
            extra.push(format!("also moving {}", files(g.other_moving)));
        }
        if g.jobs_running > 0 {
            extra.push(jobs(g.jobs_running));
        }
        (h, d)
    } else if g.other_moving > 0 {
        let d = if g.jobs_running > 0 {
            jobs(g.jobs_running)
        } else {
            "Syncs and uploads in progress".to_string()
        };
        (format!("Moving {}", files(g.other_moving)), d)
    } else if g.jobs_running > 0 {
        (jobs(g.jobs_running), "Checking what changed".to_string())
    } else if g.writers > 0 {
        (
            format!("Copying files into {}", folders(&g.writer_folders)),
            format!("{} still being copied in", files(g.writers)),
        )
    } else if g.peers_active {
        (
            "Syncing with your devices".to_string(),
            "Device-to-device transfer in progress".to_string(),
        )
    } else if g.engine_running {
        (
            "All caught up".to_string(),
            "Nothing moving right now".to_string(),
        )
    } else {
        (
            "Engine not running".to_string(),
            "Nothing mounted or syncing".to_string(),
        )
    };
    if !g.unchecked.is_empty() {
        extra.push(format!(
            "Could not check uploads to {}",
            g.unchecked.join(", ")
        ));
    }
    if g.peers_active && b.files_left + g.other_moving + g.jobs_running + g.writers > 0 {
        extra.push("syncing with your devices".to_string());
    }
    for e in extra {
        detail.push_str(" \u{00b7} ");
        detail.push_str(&e);
    }
    (headline, detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pending::QueuedFile;

    fn q(name: &str, size: i64, uploading: bool) -> QueuedFile {
        QueuedFile {
            name: name.into(),
            size,
            uploading,
            tries: 0,
        }
    }
    fn mount(point: &str, fs: &str, queued: Vec<QueuedFile>) -> MountCheck {
        MountCheck::Known(MountState {
            mount_point: point.into(),
            fs: fs.into(),
            name: point.rsplit('/').next().unwrap().into(),
            queued,
            writers: 0,
        })
    }
    fn mv(name: &str, done: i64) -> Moving {
        Moving {
            mount_point: "/m/Internxt".into(),
            name: name.into(),
            done,
        }
    }
    const M: &str = "/m/Internxt";

    #[test]
    fn a_batch_is_honest_from_start_to_finish() {
        let mut t = Tracker::new();
        // A uploading 50 of 100, B waiting.
        let c = [mount(
            M,
            "Internxt:",
            vec![q("A", 100, true), q("B", 100, false)],
        )];
        let p = t.observe(Some(&c), &[mv("A", 50)], 0);
        assert_eq!((p.percent, p.files_left), (Some(25), 2));
        assert_eq!(p.folders, vec!["Internxt".to_string()]);
        // A left core/stats but the queue (not re-checked) still says uploading: keep 25%, not 0.
        let p = t.observe(None, &[], 0);
        assert_eq!(p.percent, Some(25));
        // A check shows A waiting to retry: its next attempt starts at zero.
        let c = [mount(
            M,
            "Internxt:",
            vec![q("A", 100, false), q("B", 100, false)],
        )];
        assert_eq!(t.observe(Some(&c), &[], 0).percent, Some(0));
        // A moves again and lands.
        t.observe(None, &[mv("A", 100)], 0);
        let c = [mount(M, "Internxt:", vec![q("B", 100, false)])];
        let p = t.observe(Some(&c), &[], 0);
        assert_eq!((p.files_done, p.files_left, p.percent), (1, 1, Some(50)));
        // C joins: the batch grows and the percentage drops honestly.
        let c = [mount(
            M,
            "Internxt:",
            vec![q("B", 100, false), q("C", 200, false)],
        )];
        assert_eq!(t.observe(Some(&c), &[], 0).percent, Some(25));
        // Everything fully sent but still queued: 99, never 100.
        let p = t.observe(None, &[mv("B", 100), mv("C", 200)], 0);
        assert_eq!(p.percent, Some(99));
        // All land: empty batch, no percentage; the next file starts from 0.
        let c = [mount(M, "Internxt:", vec![])];
        let p = t.observe(Some(&c), &[], 0);
        assert_eq!((p.files_left, p.percent), (0, None));
        let c = [mount(M, "Internxt:", vec![q("D", 10, false)])];
        let p = t.observe(Some(&c), &[], 0);
        assert_eq!((p.files_done, p.percent), (0, Some(0)));
    }

    #[test]
    fn a_failed_check_changes_nothing_and_an_unmount_leaves_the_total() {
        let mut t = Tracker::new();
        let c = [mount(M, "Internxt:", vec![q("A", 100, true)])];
        t.observe(Some(&c), &[mv("A", 40)], 0);
        let unknown = [MountCheck::Unknown {
            mount_point: M.into(),
            name: "Internxt".into(),
            why: "timeout".into(),
        }];
        let p = t.observe(Some(&unknown), &[mv("A", 40)], 0);
        assert_eq!((p.files_done, p.files_left, p.percent), (0, 1, Some(40)));
        // The folder is no longer mounted at all: its files leave, none counted as arrived.
        let p = t.observe(Some(&[]), &[], 0);
        assert_eq!((p.files_done, p.files_left, p.bytes_total), (0, 0, 0));
    }

    #[test]
    fn a_file_that_never_moved_is_not_counted_as_arrived() {
        let mut t = Tracker::new();
        let c = [mount(
            M,
            "Internxt:",
            vec![q("A", 100, false), q("B", 100, false)],
        )];
        t.observe(Some(&c), &[], 0);
        // A renamed before it moved: it drops from the total rather than counting as done.
        let c = [mount(
            M,
            "Internxt:",
            vec![q("B", 100, false), q("A2", 100, false)],
        )];
        let p = t.observe(Some(&c), &[], 0);
        assert_eq!((p.files_done, p.bytes_total), (0, 200));
    }

    #[test]
    fn unknown_sizes_give_no_percentage_and_unmatched_uploads_keep_the_batch() {
        let mut t = Tracker::new();
        let c = [mount(M, "Internxt:", vec![q("A", -1, false)])];
        assert_eq!(t.observe(Some(&c), &[], 0).percent, None);
        let mut t = Tracker::new();
        let c = [mount(M, "Internxt:", vec![q("A", 100, true)])];
        t.observe(Some(&c), &[mv("A", 100)], 0);
        let c = [mount(M, "Internxt:", vec![])];
        // A landed; a new mount upload is moving but not yet in any queue: no reset under it.
        let p = t.observe(Some(&c), &[], 1);
        assert_eq!(p.files_done, 1);
        let p = t.observe(None, &[], 1);
        assert_eq!(p.files_done, 1);
        let p = t.observe(None, &[], 0);
        assert_eq!(p.files_done, 0);
    }

    fn tr(name: &str, src: &str, dst: &str) -> Transfer {
        Transfer {
            name: name.into(),
            src_fs: src.into(),
            dst_fs: dst.into(),
            ..Default::default()
        }
    }

    #[test]
    fn transfers_match_their_folder_by_queue_then_fs_then_cache_dir() {
        let a = mount("/m/Internxt", "Internxt:", vec![q("x.mkv", 1, true)]);
        let b = mount("/m/Photos", "Internxt:Photos", vec![q("x.mkv", 1, true)]);
        let only = mount("/m/R2", "R2:", vec![q("y.bin", 1, true)]);
        let all = [a, b, only];
        let t = tr("y.bin", ":local{ab}:/c/vfs/R2", "/resolved/path");
        assert_eq!(match_mount(&t, &all).unwrap().mount_point, "/m/R2");
        let t = tr("x.mkv", ":local{ab}:/c/vfs/Internxt", "Internxt:Photos");
        assert_eq!(match_mount(&t, &all).unwrap().mount_point, "/m/Photos");
        let t = tr("x.mkv", ":local{ab}:/c/vfs/Internxt/Photos", "?");
        assert_eq!(match_mount(&t, &all).unwrap().mount_point, "/m/Photos");
        let t = tr("x.mkv", ":local{ab}:/c/vfs/Internxt", "?");
        assert_eq!(match_mount(&t, &all).unwrap().mount_point, "/m/Internxt");
        let t = tr("z.bin", ":local{ab}:/c/vfs/R2", "R2:");
        assert!(match_mount(&t, &all).is_none());
        assert_eq!(cache_suffix("Internxt:Photos/"), "vfs/Internxt/Photos");
    }

    fn gb(n: i64) -> String {
        format!("{n} B")
    }

    #[test]
    fn the_status_line_says_what_is_happening() {
        let s = |g: &Glance| summary(g, gb);
        let mut g = Glance {
            engine_running: true,
            ..Default::default()
        };
        assert_eq!(
            s(&g),
            ("All caught up".into(), "Nothing moving right now".into())
        );
        g.engine_running = false;
        assert_eq!(s(&g).0, "Engine not running");
        g.engine_running = true;
        g.batch = Progress {
            files_left: 11,
            files_done: 0,
            bytes_done: 5,
            bytes_total: 100,
            percent: Some(5),
            folders: vec!["Internxt".into()],
        };
        assert_eq!(
            s(&g),
            (
                "Uploading 11 files to Internxt, 5%".into(),
                "5 B of 100 B sent".into()
            )
        );
        g.writers = 2;
        g.other_moving = 1;
        g.jobs_running = 1;
        g.unchecked = vec!["Proton".into()];
        assert_eq!(
            s(&g).1,
            "5 B of 100 B sent \u{00b7} 2 files more being copied in \u{00b7} also moving 1 file \u{00b7} 1 sync or backup running \u{00b7} Could not check uploads to Proton"
        );
        let g = Glance {
            other_moving: 1,
            engine_running: true,
            ..Default::default()
        };
        assert_eq!(s(&g).0, "Moving 1 file");
        let g = Glance {
            jobs_running: 2,
            engine_running: true,
            ..Default::default()
        };
        assert_eq!(s(&g).0, "2 syncs or backups running");
        let g = Glance {
            writers: 1,
            writer_folders: vec!["Internxt".into()],
            engine_running: true,
            ..Default::default()
        };
        assert_eq!(
            s(&g),
            (
                "Copying files into Internxt".into(),
                "1 file still being copied in".into()
            )
        );
        let g = Glance {
            batch: Progress {
                files_left: 2,
                percent: None,
                folders: vec!["A".into(), "B".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            s(&g),
            (
                "Uploading 2 files to 2 folders".into(),
                "2 files waiting to finish".into()
            )
        );
    }
}
