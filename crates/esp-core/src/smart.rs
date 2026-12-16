//! Smart sync: decide, from our own local manifest, exactly which files a sync needs to upload.
//!
//! One comparison engine for every remote. Per file, the restic/borg/rsync quick-check against what
//! WE last uploaded (not against what the destination can report):
//!
//! ```text
//! no manifest row                       -> upload (new)
//! row size == size && row mtime == mtime -> skip   (no network, no hashing)
//! otherwise                             -> upload (changed)
//! ```
//!
//! rclone then becomes pure transport: it is handed only the upload set (a raw files-from list) and
//! told to transfer those unconditionally (`IgnoreTimes`), so a backend that cannot compare well
//! (Internxt) neither re-uploads everything nor silently skips a same-size edit.
//!
//! Two passes keep the manifest honest against reality, both from ONE metadata-only remote listing:
//! - Cold start (no rows for this destination yet): a local file whose remote counterpart already
//!   exists at the same size is ADOPTED as `Trust::Present` (zero bytes moved, and never claimed as
//!   uploaded by us). Everything else uploads.
//! - Reconcile (daily, or on the user's "Re-check"): a row whose remote file is gone or has the wrong
//!   size (deleted out of band, or a partial upload) is dropped, so it re-uploads.
//!
//! A manifest row is written for an upload ONLY after rclone reports that file transferred.
//!
//! Scope (v1): local-folder sources in Copy mode. Mirror (which deletes) and remote sources keep the
//! plain rclone path until smart deletions get their own careful pass.

use crate::jobs::{Job, SyncMode};
use crate::manifest::{Entry, Manifest, Stamp, Trust};
use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Re-check a destination against a real listing at most this often (plus on demand).
pub const RECONCILE_EVERY_SECS: i64 = 24 * 60 * 60;

/// One regular file under the sync source, as the planner sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalFile {
    /// Path relative to the source root, `/`-separated (the destination path too).
    pub path: String,
    pub size: u64,
    /// Whole-second mtime (clouds round to seconds; ns would only add false mismatches).
    pub mtime_s: i64,
}

/// What the remote holds, from one listing: path -> size (`-1` when the backend cannot say).
pub type Listing = HashMap<String, i64>;

/// The pure decision for one run, before anything is written.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// Files to upload (new or changed). Stamped `Uploaded` only after they transfer.
    pub upload: Vec<LocalFile>,
    /// Files skipped because the manifest already matches them.
    pub unchanged: usize,
    /// Files adopted as `Present` this run (cold start), stamped immediately.
    pub adopt: Vec<LocalFile>,
    /// Rows dropped by reconcile (remote missing or wrong size); these files are in `upload`.
    pub healed: Vec<String>,
    /// Rows for files no longer in the source; forgotten.
    pub evict: Vec<String>,
}

/// Decide what to upload. `listing` is `Some` when a remote listing was taken this run (cold start
/// or reconcile); `None` means trust the manifest alone (the fast, no-network path).
pub fn decide(
    rows: &HashMap<String, Entry>,
    local: &[LocalFile],
    listing: Option<&Listing>,
) -> Decision {
    let mut d = Decision::default();
    let cold = rows.is_empty();

    // Reconcile: a recorded file the remote no longer holds (or holds at a different size) is
    // dropped so it uploads again. A size of -1 means the backend cannot report one: existence only.
    let mut dropped: HashSet<&str> = HashSet::new();
    if let Some(listing) = listing {
        for (path, entry) in rows {
            let ok = match listing.get(path) {
                None => false,
                Some(&remote) => remote < 0 || remote as u64 == entry.size,
            };
            if !ok {
                dropped.insert(path.as_str());
            }
        }
    }

    let mut seen: HashSet<&str> = HashSet::with_capacity(local.len());
    for f in local {
        seen.insert(f.path.as_str());
        let row = rows
            .get(&f.path)
            .filter(|_| !dropped.contains(f.path.as_str()));
        match row {
            Some(e) if e.size == f.size && e.mtime_s == f.mtime_s => d.unchanged += 1,
            Some(_) => d.upload.push(f.clone()),
            None => {
                // Cold start only: adopt what is provably there at the same size, without moving it.
                let adoptable = cold
                    && listing
                        .and_then(|l| l.get(&f.path))
                        .is_some_and(|&remote| remote >= 0 && remote as u64 == f.size);
                if adoptable {
                    d.adopt.push(f.clone());
                    d.unchanged += 1;
                } else {
                    d.upload.push(f.clone());
                }
            }
        }
    }

    let mut healed: Vec<String> = dropped
        .iter()
        .filter(|p| seen.contains(**p))
        .map(|p| p.to_string())
        .collect();
    healed.sort();
    d.healed = healed;
    let mut evict: Vec<String> = rows
        .keys()
        .filter(|p| !seen.contains(p.as_str()))
        .cloned()
        .collect();
    evict.sort();
    d.evict = evict;
    d
}

/// True when this job runs through the manifest (v1: a local folder copied to anywhere).
pub fn applies(job: &Job) -> bool {
    job.mode == SyncMode::Copy && job.src.remote.is_none() && !job.src.path.is_empty()
}

/// Walk the local source like rclone's local backend does by default: regular files only,
/// symlinks not followed. Fails (so the caller falls back to plain rclone) on anything a raw
/// files-from list cannot carry: a non-UTF-8 name, or a line break inside a name.
pub fn walk_local(root: &Path) -> Result<Vec<LocalFile>> {
    let meta = std::fs::symlink_metadata(root)
        .with_context(|| format!("reading the source folder {}", root.display()))?;
    if !meta.is_dir() {
        bail!("the source {} is not a folder", root.display());
    }
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let rd = std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?;
        for entry in rd {
            let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                bail!("a name under {} is not valid UTF-8", dir.display());
            };
            if name.contains('\n') || name.contains('\r') {
                bail!("a name under {} contains a line break", dir.display());
            }
            let rel = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push((entry.path(), rel));
            } else if ft.is_file() {
                let md = entry.metadata()?;
                out.push(LocalFile {
                    path: rel,
                    size: md.len(),
                    mtime_s: mtime_secs(&md),
                });
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn mtime_secs(md: &std::fs::Metadata) -> i64 {
    match md.modified() {
        Ok(t) => match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            Err(e) => -(e.duration().as_secs_f64().ceil() as i64),
        },
        Err(_) => 0,
    }
}

/// A run's plan: what to upload, what was skipped, and the raw files-from list for rclone.
#[derive(Clone, Debug)]
pub struct Plan {
    /// Manifest key: the destination's rclone fs string.
    pub dst: String,
    pub upload: Vec<LocalFile>,
    /// Files in the source in total.
    pub total: usize,
    /// Skipped because already up to date (includes files adopted this run).
    pub unchanged: usize,
    /// Adopted as already present this run (cold start).
    pub adopted: usize,
    /// Re-queued by reconcile (missing or wrong size on the remote).
    pub healed: usize,
    /// Files on the remote we have adopted but not yet moved or verified ourselves.
    pub present: usize,
    /// The raw files-from list handed to rclone; `None` when there is nothing to upload.
    pub files_from: Option<PathBuf>,
}

impl Plan {
    /// Nothing to upload: the run can finish without starting rclone at all.
    pub fn is_noop(&self) -> bool {
        self.upload.is_empty()
    }

    /// Bytes this run will move.
    pub fn upload_bytes(&self) -> u64 {
        self.upload.iter().map(|f| f.size).sum()
    }

    /// One honest line for the user. Never calls an adopted (`Present`) file "backed up".
    pub fn summary(&self) -> String {
        let n = self.upload.len();
        let mut s = if n == 0 {
            format!(
                "Up to date: {} unchanged, nothing to upload",
                plural(self.unchanged, "file")
            )
        } else {
            format!(
                "{} to upload, {} unchanged",
                plural(n, "file"),
                self.unchanged
            )
        };
        if self.adopted > 0 {
            s.push_str(&format!(
                "; found {} already there (not re-uploaded)",
                plural(self.adopted, "file")
            ));
        }
        if self.healed > 0 {
            s.push_str(&format!(
                "; {} missing on the destination, re-sending",
                plural(self.healed, "file")
            ));
        }
        s
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// How a run should go.
#[derive(Debug)]
pub enum Prepared {
    /// Through the manifest.
    Smart(Plan),
    /// Plain rclone, as before (not applicable, or something the planner could not handle). The
    /// string says why, for the diagnostics log.
    Passthrough(String),
}

/// Plan a run against the default manifest, listing the remote through the daemon on `port` when
/// needed. `force_reconcile` is the user's "Re-check". Blocking (walks the source, may list the
/// remote): call it from a worker thread.
pub fn prepare(port: u16, job: &Job, run_tag: &str, force_reconcile: bool) -> Prepared {
    if !applies(job) {
        return Prepared::Passthrough("not a local-folder Copy".into());
    }
    let mut manifest = match Manifest::open_default() {
        Ok(m) => m,
        Err(e) => return Prepared::Passthrough(format!("manifest unavailable: {e:#}")),
    };
    let lists_dir = match crate::manifest::default_path() {
        Ok(p) => p.with_file_name("lists"),
        Err(e) => return Prepared::Passthrough(format!("{e:#}")),
    };
    let dst_fs = job.dst.fs();
    prepare_with(
        &mut manifest,
        job,
        &lists_dir,
        run_tag,
        force_reconcile,
        crate::jobs::now_unix(),
        || list_remote(port, &dst_fs),
    )
}

/// The planner with its I/O injected, so it is testable without a daemon.
#[allow(clippy::too_many_arguments)]
pub fn prepare_with(
    manifest: &mut Manifest,
    job: &Job,
    lists_dir: &Path,
    run_tag: &str,
    force_reconcile: bool,
    now: i64,
    list: impl FnOnce() -> Result<Listing>,
) -> Prepared {
    if !applies(job) {
        return Prepared::Passthrough("not a local-folder Copy".into());
    }
    let local = match walk_local(Path::new(&job.src.path)) {
        Ok(l) => l,
        Err(e) => return Prepared::Passthrough(format!("{e:#}")),
    };
    let dst = job.dst.fs();
    let rows = match manifest.entries(&dst) {
        Ok(r) => r,
        Err(e) => return Prepared::Passthrough(format!("manifest read: {e:#}")),
    };
    let due = match manifest.last_reconcile(&dst) {
        Ok(Some(t)) => now - t >= RECONCILE_EVERY_SECS,
        _ => true,
    };
    let want_listing = rows.is_empty() || force_reconcile || due;
    let listing = if want_listing {
        match list() {
            Ok(l) => Some(l),
            // Cold start with no listing would mean re-uploading everything: the exact storm this
            // exists to prevent. Let rclone compare instead, as it did before.
            Err(e) if rows.is_empty() => {
                return Prepared::Passthrough(format!("could not list the destination: {e:#}"))
            }
            // A warm manifest without a fresh listing is still trustworthy; reconcile next time.
            Err(_) => None,
        }
    } else {
        None
    };

    let d = decide(&rows, &local, listing.as_ref());
    let adopt: Vec<Stamp> = d
        .adopt
        .iter()
        .map(|f| Stamp {
            path: f.path.clone(),
            size: f.size,
            mtime_s: f.mtime_s,
            trust: Trust::Present,
        })
        .collect();
    let mut gone = d.healed.clone();
    gone.extend(d.evict.iter().cloned());
    let write = manifest
        .remove(&dst, &gone)
        .and_then(|_| manifest.stamp(&dst, &adopt, now))
        .and_then(|_| match listing {
            Some(_) => manifest.set_reconciled(&dst, now),
            None => Ok(()),
        });
    if let Err(e) = write {
        return Prepared::Passthrough(format!("manifest write: {e:#}"));
    }

    let files_from = if d.upload.is_empty() {
        None
    } else {
        match write_files_from(lists_dir, run_tag, &d.upload) {
            Ok(p) => Some(p),
            Err(e) => return Prepared::Passthrough(format!("{e:#}")),
        }
    };
    let present = manifest.present_count(&dst).unwrap_or(0);
    Prepared::Smart(Plan {
        dst,
        total: local.len(),
        unchanged: d.unchanged,
        adopted: d.adopt.len(),
        healed: d.healed.len(),
        present,
        upload: d.upload,
        files_from,
    })
}

fn write_files_from(dir: &Path, run_tag: &str, files: &[LocalFile]) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let safe: String = run_tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let path = dir.join(format!("{safe}-{}.list", std::process::id()));
    let mut body = String::with_capacity(files.len() * 32);
    for f in files {
        body.push_str(&f.path);
        body.push('\n');
    }
    std::fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// One recursive, metadata-only listing of the destination: path -> size. A destination folder
/// that does not exist yet is simply empty.
pub fn list_remote(port: u16, fs: &str) -> Result<Listing> {
    let req = serde_json::json!({
        "fs": fs,
        "remote": "",
        "opt": { "recurse": true, "filesOnly": true, "noModTime": true, "noMimeType": true },
    });
    let reply = match crate::engine::rc_at(port, "operations/list", req) {
        Ok(r) => r,
        Err(e) if format!("{e:#}").contains("directory not found") => return Ok(Listing::new()),
        Err(e) => return Err(e),
    };
    Ok(parse_listing(&reply))
}

fn parse_listing(reply: &serde_json::Value) -> Listing {
    reply
        .get("list")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter(|e| !e.get("IsDir").and_then(|v| v.as_bool()).unwrap_or(false))
                .filter_map(|e| {
                    Some((
                        e.get("Path")?.as_str()?.to_string(),
                        e.get("Size").and_then(|v| v.as_i64()).unwrap_or(-1),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The rc `_filter` and extra `_config` keys that make rclone transfer exactly the planned files.
pub fn rc_overrides(plan: &Plan) -> Option<(serde_json::Value, serde_json::Value)> {
    let list = plan.files_from.as_ref()?;
    Some((
        serde_json::json!({ "FilesFromRaw": [list.to_string_lossy()] }),
        // The manifest already decided these changed: transfer them unconditionally, so a backend
        // that compares by size alone cannot skip a same-size edit.
        serde_json::json!({ "IgnoreTimes": true }),
    ))
}

/// Names rclone reports as transferred without error in `group` (for a run that did not fully
/// succeed). rclone keeps a bounded recent list; anything not reported simply uploads next time.
pub fn transferred_ok(port: u16, group: &str) -> HashSet<String> {
    crate::engine::rc_at(
        port,
        "core/transferred",
        serde_json::json!({ "group": group }),
    )
    .ok()
    .and_then(|v| v.get("transferred").and_then(|t| t.as_array()).cloned())
    .map(|items| {
        items
            .iter()
            .filter(|t| {
                t.get("error")
                    .and_then(|e| e.as_str())
                    .is_none_or(|e| e.is_empty())
                    && !t.get("checked").and_then(|c| c.as_bool()).unwrap_or(false)
            })
            .filter_map(|t| t.get("name")?.as_str().map(str::to_string))
            .collect()
    })
    .unwrap_or_default()
}

/// Record a finished run. On success every planned file is stamped `Uploaded`; otherwise only the
/// ones in `ok` (what rclone confirmed). The files-from list is removed either way. Returns how
/// many rows were stamped.
pub fn commit(plan: &Plan, success: bool, ok: &HashSet<String>) -> Result<usize> {
    let mut manifest = Manifest::open_default()?;
    commit_with(&mut manifest, plan, success, ok, crate::jobs::now_unix())
}

pub fn commit_with(
    manifest: &mut Manifest,
    plan: &Plan,
    success: bool,
    ok: &HashSet<String>,
    now: i64,
) -> Result<usize> {
    let stamps: Vec<Stamp> = plan
        .upload
        .iter()
        .filter(|f| success || ok.contains(&f.path))
        .map(|f| Stamp {
            path: f.path.clone(),
            size: f.size,
            mtime_s: f.mtime_s,
            trust: Trust::Uploaded,
        })
        .collect();
    let res = manifest.stamp(&plan.dst, &stamps, now);
    discard(plan);
    res.map(|_| stamps.len())
}

/// Remove the plan's files-from list (a run that never started, or one that finished).
pub fn discard(plan: &Plan) {
    if let Some(p) = &plan.files_from {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{Endpoint, Schedule};

    fn lf(path: &str, size: u64, mtime_s: i64) -> LocalFile {
        LocalFile {
            path: path.into(),
            size,
            mtime_s,
        }
    }

    fn row(size: u64, mtime_s: i64) -> Entry {
        Entry {
            size,
            mtime_s,
            trust: Trust::Uploaded,
        }
    }

    fn paths(v: &[LocalFile]) -> Vec<&str> {
        v.iter().map(|f| f.path.as_str()).collect()
    }

    #[test]
    fn truth_table_new_unchanged_size_and_mtime_changes() {
        let rows = HashMap::from([
            ("same".to_string(), row(10, 100)),
            ("grew".to_string(), row(10, 100)),
            ("touched".to_string(), row(10, 100)),
        ]);
        let local = vec![
            lf("grew", 11, 100),
            lf("new", 5, 1),
            lf("same", 10, 100),
            lf("touched", 10, 101),
        ];
        let d = decide(&rows, &local, None);
        assert_eq!(paths(&d.upload), vec!["grew", "new", "touched"]);
        assert_eq!(d.unchanged, 1);
        assert!(d.adopt.is_empty() && d.healed.is_empty() && d.evict.is_empty());
    }

    #[test]
    fn cold_start_adopts_same_size_remote_files_as_present() {
        let listing = Listing::from([
            ("a".to_string(), 10),
            ("b".to_string(), 99), // size differs: must upload, never adopt
            ("gone-locally".to_string(), 3),
        ]);
        let local = vec![lf("a", 10, 5), lf("b", 10, 5), lf("c", 1, 5)];
        let d = decide(&HashMap::new(), &local, Some(&listing));
        assert_eq!(paths(&d.adopt), vec!["a"]);
        assert_eq!(paths(&d.upload), vec!["b", "c"]);
        assert_eq!(d.unchanged, 1);
    }

    #[test]
    fn warm_runs_never_adopt_an_unrecorded_file() {
        // A file we never uploaded from here, with a same-size twin on the remote, could be a real
        // same-size local edit: once the manifest is warm, only cold start may adopt.
        let rows = HashMap::from([("known".to_string(), row(1, 1))]);
        let listing = Listing::from([("known".to_string(), 1), ("fresh".to_string(), 4)]);
        let d = decide(
            &rows,
            &[lf("known", 1, 1), lf("fresh", 4, 9)],
            Some(&listing),
        );
        assert_eq!(paths(&d.upload), vec!["fresh"]);
        assert!(d.adopt.is_empty());
    }

    #[test]
    fn reconcile_heals_missing_and_wrong_size_remote_files() {
        let rows = HashMap::from([
            ("ok".to_string(), row(4, 1)),
            ("deleted-out-of-band".to_string(), row(4, 1)),
            ("partial".to_string(), row(4, 1)),
            ("unknown-size".to_string(), row(4, 1)),
        ]);
        let listing = Listing::from([
            ("ok".to_string(), 4),
            ("partial".to_string(), 2),
            ("unknown-size".to_string(), -1),
        ]);
        let local = vec![
            lf("deleted-out-of-band", 4, 1),
            lf("ok", 4, 1),
            lf("partial", 4, 1),
            lf("unknown-size", 4, 1),
        ];
        let d = decide(&rows, &local, Some(&listing));
        assert_eq!(paths(&d.upload), vec!["deleted-out-of-band", "partial"]);
        assert_eq!(d.healed, vec!["deleted-out-of-band", "partial"]);
        assert_eq!(d.unchanged, 2);
    }

    #[test]
    fn rows_for_files_gone_from_the_source_are_evicted() {
        let rows = HashMap::from([
            ("old".to_string(), row(1, 1)),
            ("kept".to_string(), row(1, 1)),
        ]);
        let d = decide(&rows, &[lf("kept", 1, 1)], None);
        assert_eq!(d.evict, vec!["old"]);
        assert!(d.upload.is_empty());
    }

    // --- prepare/commit through a real manifest and a real folder --------------------------------

    struct Fixture {
        root: PathBuf,
        src: PathBuf,
        manifest: Manifest,
        job: Job,
    }

    fn fixture(name: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "oortery-smart-{name}-{}-{}",
            std::process::id(),
            crate::jobs::now_unix()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), b"aaaa").unwrap();
        std::fs::write(src.join("sub/b.txt"), b"bbbbbbbb").unwrap();
        let manifest = Manifest::open(&root.join("m/manifest.db")).unwrap();
        let job = Job {
            id: "t".into(),
            name: "t".into(),
            src: Endpoint::local(src.to_string_lossy()),
            dst: Endpoint::remote("r", "dest"),
            mode: SyncMode::Copy,
            schedule: Schedule::default(),
            last_run: None,
            at: None,
        };
        Fixture {
            root,
            src,
            manifest,
            job,
        }
    }

    fn plan(fx: &mut Fixture, force: bool, now: i64, listing: Result<Listing>) -> Prepared {
        let lists = fx.root.join("lists");
        prepare_with(
            &mut fx.manifest,
            &fx.job,
            &lists,
            "oortery/t/1",
            force,
            now,
            || listing,
        )
    }

    fn smart(p: Prepared) -> Plan {
        match p {
            Prepared::Smart(p) => p,
            Prepared::Passthrough(why) => panic!("expected a smart plan, got passthrough: {why}"),
        }
    }

    #[test]
    fn first_run_uploads_all_then_rerun_uploads_nothing() {
        let mut fx = fixture("rerun");
        let p = smart(plan(&mut fx, false, 1000, Ok(Listing::new())));
        assert_eq!(paths(&p.upload), vec!["a.txt", "sub/b.txt"]);
        let list = std::fs::read_to_string(p.files_from.as_ref().unwrap()).unwrap();
        assert_eq!(list, "a.txt\nsub/b.txt\n");
        assert_eq!(
            commit_with(&mut fx.manifest, &p, true, &HashSet::new(), 1001).unwrap(),
            2
        );
        assert!(
            !p.files_from.as_ref().unwrap().exists(),
            "list is cleaned up"
        );

        // Second run, within the reconcile window: no listing is even requested.
        let p2 = smart(plan(
            &mut fx,
            false,
            1002,
            Err(anyhow::anyhow!("must not list")),
        ));
        assert!(p2.is_noop());
        assert_eq!(p2.unchanged, 2);
        assert!(p2.files_from.is_none());
        assert!(p2.summary().starts_with("Up to date"));
    }

    #[test]
    fn an_edit_uploads_exactly_that_file() {
        let mut fx = fixture("edit");
        let p = smart(plan(&mut fx, false, 1000, Ok(Listing::new())));
        commit_with(&mut fx.manifest, &p, true, &HashSet::new(), 1000).unwrap();
        // Same size, new mtime: the case size-only comparison misses.
        std::fs::write(fx.src.join("a.txt"), b"AAAA").unwrap();
        let f = std::fs::File::options()
            .write(true)
            .open(fx.src.join("a.txt"))
            .unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(5_000_000))
            .unwrap();
        let p2 = smart(plan(&mut fx, false, 1001, Err(anyhow::anyhow!("no list"))));
        assert_eq!(paths(&p2.upload), vec!["a.txt"]);
        assert_eq!(p2.unchanged, 1);
    }

    #[test]
    fn failed_run_records_only_confirmed_transfers() {
        let mut fx = fixture("partial");
        let p = smart(plan(&mut fx, false, 1000, Ok(Listing::new())));
        let ok = HashSet::from(["sub/b.txt".to_string()]);
        assert_eq!(
            commit_with(&mut fx.manifest, &p, false, &ok, 1000).unwrap(),
            1
        );
        let p2 = smart(plan(&mut fx, false, 1001, Err(anyhow::anyhow!("no list"))));
        assert_eq!(paths(&p2.upload), vec!["a.txt"]);
    }

    #[test]
    fn cold_start_on_existing_library_moves_nothing_and_says_so() {
        let mut fx = fixture("cold");
        let listing = Listing::from([("a.txt".to_string(), 4), ("sub/b.txt".to_string(), 8)]);
        let p = smart(plan(&mut fx, false, 1000, Ok(listing)));
        assert!(p.is_noop());
        assert_eq!((p.adopted, p.present), (2, 2));
        assert!(p.summary().contains("found 2 files already there"));
        assert!(!p.summary().contains("backed up"));
    }

    #[test]
    fn cold_start_that_cannot_list_falls_back_to_plain_rclone() {
        let mut fx = fixture("nolist");
        match plan(&mut fx, false, 1000, Err(anyhow::anyhow!("offline"))) {
            Prepared::Passthrough(why) => assert!(why.contains("offline")),
            Prepared::Smart(_) => panic!("a cold start with no listing must not re-upload all"),
        }
    }

    #[test]
    fn recheck_reuploads_a_file_deleted_on_the_remote() {
        let mut fx = fixture("recheck");
        let p = smart(plan(&mut fx, false, 1000, Ok(Listing::new())));
        commit_with(&mut fx.manifest, &p, true, &HashSet::new(), 1000).unwrap();
        let listing = Listing::from([("a.txt".to_string(), 4)]);
        let p2 = smart(plan(&mut fx, true, 1001, Ok(listing)));
        assert_eq!(paths(&p2.upload), vec!["sub/b.txt"]);
        assert_eq!(p2.healed, 1);
    }

    #[test]
    fn daily_reconcile_triggers_a_listing() {
        let mut fx = fixture("daily");
        let p = smart(plan(&mut fx, false, 1000, Ok(Listing::new())));
        commit_with(&mut fx.manifest, &p, true, &HashSet::new(), 1000).unwrap();
        let later = 1000 + RECONCILE_EVERY_SECS;
        let p2 = smart(plan(
            &mut fx,
            false,
            later,
            Ok(Listing::from([("a.txt".into(), 4)])),
        ));
        assert_eq!(paths(&p2.upload), vec!["sub/b.txt"], "the listing was used");
    }

    #[test]
    fn mirror_and_remote_sources_keep_the_plain_path() {
        let mut fx = fixture("scope");
        fx.job.mode = SyncMode::Mirror;
        assert!(matches!(
            plan(&mut fx, false, 1, Ok(Listing::new())),
            Prepared::Passthrough(_)
        ));
        fx.job.mode = SyncMode::Copy;
        fx.job.src = Endpoint::remote("r", "x");
        assert!(matches!(
            plan(&mut fx, false, 1, Ok(Listing::new())),
            Prepared::Passthrough(_)
        ));
    }

    #[test]
    fn walk_skips_symlinks_and_refuses_unlistable_names() {
        let fx = fixture("walk");
        #[cfg(unix)]
        std::os::unix::fs::symlink(fx.src.join("a.txt"), fx.src.join("link.txt")).unwrap();
        let files = walk_local(&fx.src).unwrap();
        assert_eq!(paths(&files), vec!["a.txt", "sub/b.txt"]);
        std::fs::write(fx.src.join("bad\nname"), b"x").unwrap();
        assert!(walk_local(&fx.src).is_err());
    }

    #[test]
    fn listing_parse_keeps_files_and_unknown_sizes() {
        let reply = serde_json::json!({ "list": [
            { "Path": "a", "Size": 3, "IsDir": false },
            { "Path": "d", "Size": -1, "IsDir": true },
            { "Path": "doc", "Size": -1, "IsDir": false },
        ]});
        let l = parse_listing(&reply);
        assert_eq!(l.len(), 2);
        assert_eq!(l["doc"], -1);
    }
}
