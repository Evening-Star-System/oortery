//! The saved Shared folders and the glue that turns one into a run (multi-device-sync S9/S10):
//! `<config dir>/shared.json` holds what the person chose (folder, devices, clouds, which cloud is
//! the copy of record, Two-way or Copy only); `<data dir>/shared/<id>/` holds what Oortery keeps
//! between runs (bisync's workdir and listings, the filters file, lease staging). Nothing here is
//! tied to a provider: a cloud is a configured rclone remote plus a path.

use crate::cloudlink::{Caps, Link, Mode, ACCESS_MARKER, OORTERY_DIR};
use crate::updater::LinkState;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CloudCfg {
    pub remote: String,
    pub path: String,
    #[serde(default)]
    pub copy_only: bool,
    #[serde(default)]
    pub record: bool,
}

impl CloudCfg {
    pub fn fs(&self) -> String {
        format!("{}:{}", self.remote, self.path.trim_matches('/'))
    }

    /// `<cloud folder>/.oortery/archive` (the root of this cloud's dated archives).
    pub fn archive_root(&self) -> String {
        crate::cloudlink::fs_join(&self.fs(), &format!("{OORTERY_DIR}/archive"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SharedFolder {
    /// Syncthing folder id (also the key for Oortery's own state).
    pub id: String,
    pub label: String,
    pub local_path: String,
    #[serde(default)]
    pub devices: Vec<String>,
    #[serde(default)]
    pub clouds: Vec<CloudCfg>,
    /// Set after the first run has completed on this device.
    #[serde(default)]
    pub first_run_done: bool,
    /// The restic backup job that snapshots this folder daily, if one was created.
    #[serde(default)]
    pub backup_id: Option<String>,
    /// Daily restic snapshots wanted (design step 7); created before the first run.
    #[serde(default = "yes")]
    pub snapshots: bool,
}

fn yes() -> bool {
    true
}

impl SharedFolder {
    /// Clouds in run order: the copy of record first.
    pub fn clouds_in_order(&self) -> Vec<&CloudCfg> {
        let mut v: Vec<&CloudCfg> = self.clouds.iter().collect();
        v.sort_by_key(|c| !c.record);
        v
    }

    pub fn validate(&self) -> Result<()> {
        if self.clouds.iter().filter(|c| c.record).count() > 1 {
            bail!("only one cloud can be the copy of record");
        }
        if !self.clouds.is_empty() && !self.clouds.iter().any(|c| c.record) {
            bail!("choose which cloud is the copy of record");
        }
        Ok(())
    }

    /// `<folder>/.oortery/archive` (bisync backupDir1 root, set-aside files).
    pub fn local_archive_root(&self) -> PathBuf {
        Path::new(&self.local_path)
            .join(OORTERY_DIR)
            .join("archive")
    }
}

pub fn store_path() -> Result<PathBuf> {
    Ok(crate::jobs::config_dir()?.join("shared.json"))
}

pub fn load() -> Result<Vec<SharedFolder>> {
    crate::jobs::load_store(&store_path()?)
}

pub fn save(folders: &[SharedFolder]) -> Result<()> {
    for f in folders {
        f.validate()?;
    }
    let path = store_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(folders)?)?;
    std::fs::rename(&tmp, &path).context("saving shared folders")
}

/// Oortery's per-folder working directory: `<data dir>/shared/<id>`.
pub fn state_dir(id: &str) -> Result<PathBuf> {
    Ok(crate::ledger::data_dir()
        .context("no data directory")?
        .join("shared")
        .join(id))
}

/// Does `inner` lie inside (or equal) `outer`? Plain path prefix on normalized components.
fn within(inner: &str, outer: &str) -> bool {
    let a: Vec<&str> = inner.split('/').filter(|s| !s.is_empty()).collect();
    let b: Vec<&str> = outer.split('/').filter(|s| !s.is_empty()).collect();
    a.len() >= b.len() && a[..b.len()] == b[..]
}

/// Refuse a Copy/Mirror job that touches a Shared folder or one of its cloud folders (design step
/// 12): two writers on one tree is exactly what the Shared folder exists to avoid.
pub fn job_overlap(job: &crate::jobs::Job, folders: &[SharedFolder]) -> Option<String> {
    for f in folders {
        for ep in [&job.src, &job.dst] {
            match &ep.remote {
                None => {
                    if within(&ep.path, &f.local_path) || within(&f.local_path, &ep.path) {
                        return Some(format!(
                            "This job overlaps the Shared folder \"{}\".",
                            f.label
                        ));
                    }
                }
                Some(r) => {
                    for c in &f.clouds {
                        if &c.remote == r
                            && (within(&ep.path, &c.path) || within(&c.path, &ep.path))
                        {
                            return Some(format!(
                                "This job overlaps the cloud copy of the Shared folder \"{}\".",
                                f.label
                            ));
                        }
                    }
                }
            }
        }
    }
    None
}

/// Build the Links for one run (record first), with this run's archive stamp.
pub fn links_for(
    f: &SharedFolder,
    caps: &dyn Fn(&str) -> Result<Caps>,
    stamp: &str,
) -> Result<Vec<(Link, Mode, LinkState)>> {
    let dir = state_dir(&f.id)?;
    std::fs::create_dir_all(&dir)?;
    let filters = dir.join("filters.txt");
    crate::cloudlink::write_filters(&filters)?;
    let mut out = Vec::new();
    for (i, c) in f.clouds_in_order().into_iter().enumerate() {
        let key = format!("{}-{}", f.id, slug(&c.fs()));
        let state = load_link_state(&dir, &key).unwrap_or(LinkState {
            key: key.clone(),
            ..Default::default()
        });
        let link = Link {
            local: f.local_path.clone(),
            cloud: c.fs(),
            local_archive: f.local_archive_root().join(stamp).to_string_lossy().into(),
            cloud_archive: format!("{}/{stamp}", c.archive_root()),
            filters_file: filters.to_string_lossy().into(),
            workdir: dir
                .join(format!("bisync-{i}-{}", slug(&c.fs())))
                .to_string_lossy()
                .into(),
            max_delete_pct: 20,
            caps: caps(&c.fs())?,
        };
        out.push((
            link,
            if c.copy_only {
                Mode::CopyOnly
            } else {
                Mode::TwoWay
            },
            state,
        ));
    }
    Ok(out)
}

fn slug(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn load_link_state(dir: &Path, key: &str) -> Option<LinkState> {
    serde_json::from_slice(&std::fs::read(dir.join(format!("{key}.json"))).ok()?).ok()
}

pub fn save_link_state(id: &str, st: &LinkState) -> Result<()> {
    let dir = state_dir(id)?;
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join(format!("{}.json", st.key)),
        serde_json::to_vec_pretty(st)?,
    )?;
    Ok(())
}

/// FNV-1a 64-bit: a small, stable fingerprint (never changes between versions), used only to keep
/// two folders with the same name apart.
fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Where a folder's daily snapshots live on its copy of record (rev 6.7.1): one hidden
/// `.oortery/restic/<leaf>-<8 hex>` at the top of that remote, or at the top of its bucket when the
/// remote's root is a bare bucket list (fsinfo of `<remote>:` says Root "", BucketBased and
/// BucketBasedRootOK). Never inside the folder, so deleting the folder cannot take its history.
pub fn snapshot_repo_path(record: &CloudCfg, root_info: &serde_json::Value) -> String {
    snapshot_path_and_inside(record, root_info).0
}

/// Where the snapshots go, and whether that is inside the folder: only when the copy of record is a
/// whole bucket of a bare bucket list (rev 6.7.2, 1a), where nothing outside it exists without
/// creating a bucket.
fn snapshot_path_and_inside(record: &CloudCfg, root_info: &serde_json::Value) -> (String, bool) {
    let p = record.path.trim_matches('/');
    let leaf = p
        .rsplit('/')
        .next()
        .filter(|l| !l.is_empty())
        .unwrap_or("root");
    let key = format!("{leaf}-{:08x}", fnv1a(&record.fs()) as u32);
    let feat = |k: &str| {
        root_info
            .get("Features")
            .and_then(|f| f.get(k))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    };
    let root_empty = root_info
        .get("Root")
        .and_then(|v| v.as_str())
        .is_some_and(|r| r.is_empty());
    let bare_bucket_list = root_empty && feat("BucketBased") && feat("BucketBasedRootOK");
    match (
        bare_bucket_list,
        p.split_once('/').map(|(b, _)| b).or(Some(p)),
    ) {
        (true, Some(bucket)) if !bucket.is_empty() => (
            format!("{bucket}/{OORTERY_DIR}/restic/{key}"),
            !p.contains('/'),
        ),
        _ => (format!("{OORTERY_DIR}/restic/{key}"), false),
    }
}

/// Where a folder's daily snapshots would be kept, shown in the first-run preview before anything
/// is created (rev 6.7.2, 1b).
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotPlace {
    pub repo: crate::jobs::Endpoint,
    /// True only when the copy of record is a whole bucket, so the snapshots sit inside the folder.
    pub inside: bool,
    /// The storage is bucket based behind a wrapper (BucketBased without BucketBasedRootOK, e.g.
    /// crypt), so the place may be a new top-level bucket; the preview says so.
    pub may_create_bucket: bool,
}

pub fn snapshot_place(rcd: &dyn crate::engine::RcApi, f: &SharedFolder) -> Result<SnapshotPlace> {
    let record = f
        .clouds_in_order()
        .into_iter()
        .next()
        .context("no copy of record")?
        .clone();
    let root_info = rcd
        .rc_call(
            "operations/fsinfo",
            serde_json::json!({ "fs": format!("{}:", record.remote) }),
        )
        .context("reading what the copy of record's storage can do")?;
    let (path, inside) = snapshot_path_and_inside(&record, &root_info);
    let feat = |k: &str| root_info["Features"][k].as_bool().unwrap_or(false);
    Ok(SnapshotPlace {
        repo: crate::jobs::Endpoint::remote(record.remote.clone(), path),
        inside,
        may_create_bucket: feat("BucketBased") && !feat("BucketBasedRootOK"),
    })
}

/// Create the daily snapshot backup for a Shared folder on its copy of record (see
/// `snapshot_repo_path`): a generated key saved like every other backup's, a recovery sheet in
/// Downloads, the repository initialised, 30 daily then 52 weekly kept. A snapshot job Oortery
/// already has for that same repository is reused (the folder was added again; no new sheet).
/// Returns the job and where a new recovery sheet was written.
pub fn create_snapshot_backup(
    rcd: &dyn crate::engine::RcApi,
    f: &SharedFolder,
) -> Result<(crate::backups::BackupJob, Option<PathBuf>)> {
    let repo = snapshot_place(rcd, f)?.repo;
    let mut jobs = crate::backups::load_backups().unwrap_or_default();
    if let Some(j) = jobs.iter().find(|j| j.repo == repo) {
        return Ok((j.clone(), None));
    }
    let base = format!("shared-{}", f.id);
    let mut id = base.clone();
    let mut n = 2;
    while jobs.iter().any(|j| j.id == id) {
        id = format!("{base}-{n}");
        n += 1;
    }
    let job = crate::backups::BackupJob {
        id: id.clone(),
        name: format!("{} (shared folder snapshots)", f.label),
        sources: vec![f.local_path.clone()],
        repo,
        excludes: vec![
            ".stfolder".into(),
            ".stversions".into(),
            "*.partial".into(),
            // Absolute, so only Oortery's own folder at the root is left out; a person's
            // `sub/.oortery` stays in the snapshots.
            Path::new(&f.local_path)
                .join(OORTERY_DIR)
                .to_string_lossy()
                .into(),
        ],
        schedule: crate::jobs::Schedule::Daily,
        last_run: None,
        at: None,
        retention: Some(crate::backups::Retention::standard()),
    };
    let key = crate::secret::generate_recovery_key();
    crate::backups::save_password(&id, &key)?;
    if let Err(e) = crate::backups::init_new_repo(&job) {
        // Nothing was set up: drop the key so no job or sheet ever points at it.
        crate::backups::delete_password(&id);
        return Err(e);
    }
    let sheet = crate::backups::write_recovery_sheet(&job.name, &job.repo.restic_repo(), &key)?;
    jobs.push(job.clone());
    crate::backups::save_backups(&jobs)?;
    Ok((job, Some(sheet)))
}

/// What Oortery itself keeps in a folder's `.oortery` (anything else there is the person's).
/// `restic` only in the whole-bucket case; `*.partial` is rclone's temporary name while a device
/// writes the updater note (rev 6.7.3).
const OWN_ENTRIES: &[&str] = &["archive", ACCESS_MARKER, "updater.json", "restic"];

fn foreign_entries(names: impl IntoIterator<Item = String>) -> Vec<String> {
    names
        .into_iter()
        .filter(|n| !OWN_ENTRIES.contains(&n.as_str()) && !n.ends_with(".partial"))
        .collect()
}

fn refuse_foreign(place: &str, foreign: &[String]) -> Result<()> {
    if foreign.is_empty() {
        return Ok(());
    }
    bail!(
        "{place} already has a folder named \".oortery\" with your own files in it ({}). Oortery \
         keeps its own files there and leaves that folder out of every sync, so rename it first.",
        foreign.join(", ")
    )
}

/// Refuse a local folder whose `.oortery` holds files that are not Oortery's (they would silently be
/// left out of every sync). Missing or Oortery-only is fine.
pub fn check_own_folder(local: &Path) -> Result<()> {
    let dir = local.join(OORTERY_DIR);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(());
    };
    let names = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned());
    refuse_foreign(&local.display().to_string(), &foreign_entries(names))
}

/// The same check for a cloud folder, through rclone (a missing `.oortery` is fine).
pub fn check_own_folder_cloud(rcd: &dyn crate::engine::RcApi, fs: &str) -> Result<()> {
    let Ok(v) = rcd.rc_call(
        "operations/list",
        serde_json::json!({ "fs": fs, "remote": OORTERY_DIR, "opt": { "noModTime": true } }),
    ) else {
        // A missing `.oortery` lists as an error on most backends; anything else (offline, signed
        // out) fails the run that follows anyway. Either way there is nothing to check here.
        crate::diag::info(format!(
            "{fs}: no \".oortery\" folder listed, so there was nothing of yours to check in it"
        ));
        return Ok(());
    };
    let names = v
        .get("list")
        .and_then(|l| l.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|e| e.get("Name").and_then(|n| n.as_str()).map(String::from))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    refuse_foreign(fs, &foreign_entries(names))
}

/// The rev 6.7 item 8 check on this computer's folder and every cloud folder, run before the first
/// run and before every update: a `.oortery` holding the person's own files is refused, never skipped.
pub fn check_every_side(rcd: &dyn crate::engine::RcApi, f: &SharedFolder) -> Result<()> {
    check_own_folder(Path::new(&f.local_path))?;
    for c in &f.clouds {
        check_own_folder_cloud(rcd, &c.fs())?;
    }
    Ok(())
}

/// bisync's access check (`checkAccess`, `checkFilename`) needs its marker on both sides of every
/// Two-way link: place `.oortery/oortery-check` locally and copy it to each Two-way cloud folder.
/// First makes sure no side's `.oortery` holds the person's own files.
pub fn ensure_access_markers(rcd: &dyn crate::engine::RcApi, f: &SharedFolder) -> Result<()> {
    check_every_side(rcd, f)?;
    let dir = Path::new(&f.local_path).join(OORTERY_DIR);
    std::fs::create_dir_all(&dir)?;
    let local = dir.join(ACCESS_MARKER);
    if !local.exists() {
        std::fs::write(&local, b"")?;
    }
    let marker = format!("{OORTERY_DIR}/{ACCESS_MARKER}");
    for c in f.clouds.iter().filter(|c| !c.copy_only) {
        rcd.rc_call(
            "operations/copyfile",
            serde_json::json!({ "srcFs": f.local_path, "srcRemote": marker, "dstFs": c.fs(), "dstRemote": marker }),
        )
        .with_context(|| format!("placing the access marker in {}", c.fs()))?;
    }
    Ok(())
}

/// One updater run for a Shared folder that has finished its first run: build the links, run them
/// (updater::run settles, pauses, runs each cloud with its guards, always resumes), keep bisync's
/// listing paths for next time, and clear dated archives older than 30 days on every side.
pub fn run_folder(
    st: &crate::p2p::StCtl,
    rcd: &dyn crate::engine::RcApi,
    f: &SharedFolder,
    me: (&str, &str),
) -> Result<Vec<(String, crate::updater::CloudOutcome)>> {
    if !f.first_run_done {
        bail!("the first run for \"{}\" has not been done yet", f.label);
    }
    check_every_side(rcd, f)?;
    let stamp = crate::updater::stamp_now();
    let caps = |fs: &str| crate::cloudlink::caps_at(rcd, fs);
    let mut links = links_for(f, &caps, &stamp)?;
    let scratch = state_dir(&f.id)?.join("scratch");
    let outcomes = crate::updater::run(st, rcd, &f.id, &mut links, me, &scratch)?;
    for (_, _, state) in &links {
        let _ = save_link_state(&f.id, state);
    }
    let _ = crate::updater::purge_archives(rcd, &f.local_archive_root().to_string_lossy());
    for c in &f.clouds {
        let _ = crate::updater::purge_archives(rcd, &c.archive_root());
    }
    Ok(links
        .iter()
        .map(|(l, _, _)| l.cloud.clone())
        .zip(outcomes)
        .collect())
}

/// Keeps the problem log honest under load (openspec shared-folder-run-log): a good update is logged
/// the first time after start or after a problem, then at most once an hour per folder, so success
/// lines never push error lines out of the log. A new problem state is logged once, not every run.
#[derive(Default)]
pub struct RunLogGate {
    /// Folder id -> (last state was good, when a line was last written, seconds).
    seen: std::collections::HashMap<String, (bool, i64)>,
}

impl RunLogGate {
    const HOUR: i64 = 3600;

    /// True when this good run should write its "up to date" line.
    pub fn ok_due(&mut self, id: &str, now: i64) -> bool {
        let due = match self.seen.get(id) {
            Some(&(true, at)) => now - at >= Self::HOUR,
            _ => true,
        };
        if due {
            self.seen.insert(id.to_string(), (true, now));
        }
        due
    }

    /// True when the folder moves into a problem state it was not already in.
    pub fn problem_due(&mut self, id: &str, now: i64) -> bool {
        let due = !matches!(self.seen.get(id), Some(&(false, _)));
        self.seen.insert(id.to_string(), (false, now));
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{Endpoint, Job, Schedule, SyncMode};

    fn folder() -> SharedFolder {
        SharedFolder {
            id: "vault".into(),
            label: "Vault".into(),
            local_path: "/home/u/Vault".into(),
            devices: vec![],
            clouds: vec![
                CloudCfg {
                    remote: "b".into(),
                    path: "Backups/Vault".into(),
                    copy_only: false,
                    record: false,
                },
                CloudCfg {
                    remote: "a".into(),
                    path: "Vault".into(),
                    copy_only: false,
                    record: true,
                },
            ],
            first_run_done: false,
            backup_id: None,
            snapshots: true,
        }
    }

    #[test]
    fn record_runs_first_and_only_one_record() {
        let f = folder();
        assert_eq!(f.clouds_in_order()[0].remote, "a");
        assert!(f.validate().is_ok());
        let mut two = f.clone();
        two.clouds[0].record = true;
        assert!(two.validate().is_err());
        let mut none = f.clone();
        none.clouds[1].record = false;
        assert!(none.validate().is_err());
    }

    #[test]
    fn archives_sit_inside_each_copy() {
        let f = folder();
        assert_eq!(
            f.clouds[0].archive_root(),
            "b:Backups/Vault/.oortery/archive"
        );
        assert_eq!(f.clouds[1].archive_root(), "a:Vault/.oortery/archive");
        assert_eq!(
            f.local_archive_root(),
            PathBuf::from("/home/u/Vault/.oortery/archive")
        );
    }

    #[test]
    fn snapshots_go_to_the_top_of_the_record_or_its_bucket() {
        let rec = |remote: &str, path: &str| CloudCfg {
            remote: remote.into(),
            path: path.into(),
            copy_only: false,
            record: true,
        };
        let info = |root: &str, bucket: bool, root_ok: bool| serde_json::json!({ "Root": root, "Features": { "BucketBased": bucket, "BucketBasedRootOK": root_ok } });
        // A plain drive: top of the remote.
        let p = snapshot_repo_path(&rec("proton", "Vault"), &info("", false, false));
        assert!(p.starts_with(".oortery/restic/Vault-"), "{p}");
        // A bare bucket list (s3-like): top of the folder's bucket.
        let p = snapshot_repo_path(&rec("s3", "bkt/Docs/Vault"), &info("", true, true));
        assert!(p.starts_with("bkt/.oortery/restic/Vault-"), "{p}");
        assert!(!snapshot_path_and_inside(&rec("s3", "bkt/Vault"), &info("", true, true)).1);
        // The copy of record IS a whole bucket: the only place is inside it, and that is said.
        let (p, inside) = snapshot_path_and_inside(&rec("s3", "Photos"), &info("", true, true));
        assert!(
            p.starts_with("Photos/.oortery/restic/Photos-") && inside,
            "{p}"
        );
        // An alias into a bucket (Root "bkt") and crypt (RootOK false): top of the remote.
        let p = snapshot_repo_path(&rec("al", "Vault"), &info("bkt", true, true));
        assert!(p.starts_with(".oortery/restic/Vault-"), "{p}");
        let p = snapshot_repo_path(&rec("cr", "Vault"), &info("", true, false));
        assert!(p.starts_with(".oortery/restic/Vault-"), "{p}");
        // Same name, different place: different repositories; same place: same one.
        let a = snapshot_repo_path(&rec("p", "Work/Docs"), &info("", false, false));
        let b = snapshot_repo_path(&rec("p", "Home/Docs"), &info("", false, false));
        assert_ne!(a, b);
        assert_eq!(
            a,
            snapshot_repo_path(&rec("p", "Work/Docs/"), &info("", false, false))
        );
    }

    #[test]
    fn a_persons_own_oortery_folder_is_refused() {
        let d = std::env::temp_dir().join(format!("oort-own-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".oortery/archive")).unwrap();
        std::fs::write(d.join(".oortery/oortery-check"), b"").unwrap();
        std::fs::write(d.join(".oortery/updater.json.a1b2c3d4.partial"), b"").unwrap();
        std::fs::create_dir_all(d.join(".oortery/restic")).unwrap();
        assert!(check_own_folder(&d).is_ok());
        std::fs::write(d.join(".oortery/notes.txt"), b"mine").unwrap();
        let e = check_own_folder(&d).unwrap_err().to_string();
        assert!(e.contains("notes.txt"), "{e}");
        assert!(check_own_folder(&d.join("missing")).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A storage that lists a real directory the way rclone's `operations/list` does (names only),
    /// standing in for a bare bucket list whose top level is the bucket names.
    struct DirList(PathBuf);

    impl crate::engine::RcApi for DirList {
        fn rc_call(&self, command: &str, params: serde_json::Value) -> Result<serde_json::Value> {
            assert_eq!(command, "operations/list");
            let fs = params["fs"].as_str().unwrap_or_default();
            let (_, path) = fs.split_once(':').unwrap_or(("", fs));
            let dir = self
                .0
                .join(path)
                .join(params["remote"].as_str().unwrap_or_default());
            let list: Vec<serde_json::Value> = std::fs::read_dir(&dir)?
                .filter_map(|e| e.ok())
                .map(|e| serde_json::json!({ "Name": e.file_name().to_string_lossy() }))
                .collect();
            Ok(serde_json::json!({ "list": list }))
        }
    }

    /// shared-folder-run-log R1 and R5: a day of 2-minute good updates writes at most 25 lines, a good
    /// run right after a problem always writes, and a problem state writes once.
    #[test]
    fn run_log_gate_bounds_success_lines() {
        let mut g = RunLogGate::default();
        let mut lines = 0;
        for i in 0..(24 * 30) {
            if g.ok_due("oort-test", i * 120) {
                lines += 1;
            }
        }
        assert!((24..=25).contains(&lines), "{lines}");
        let t = 24 * 3600;
        assert!(g.problem_due("oort-test", t));
        assert!(!g.problem_due("oort-test", t + 120));
        assert!(g.ok_due("oort-test", t + 240));
        assert!(!g.ok_due("oort-test", t + 360));
        assert!(g.ok_due("oort-other", t + 360));
    }

    /// Rev 6.7.3 item 8: the check runs before every update too, on this computer's folder and on
    /// every cloud folder, so a `.oortery` that gained the person's own files since the first run is
    /// refused before any sync, never silently left out.
    #[test]
    fn every_side_is_checked_before_an_update() {
        let root = std::env::temp_dir().join(format!("oort-sides-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut f = folder();
        f.local_path = root.join("local").display().to_string();
        std::fs::create_dir_all(root.join("local/.oortery")).unwrap();
        std::fs::create_dir_all(root.join("Backups/Vault/.oortery/archive")).unwrap();
        std::fs::create_dir_all(root.join("Vault")).unwrap();
        let rcd = DirList(root.clone());
        assert!(check_every_side(&rcd, &f).is_ok());
        std::fs::write(root.join("Backups/Vault/.oortery/mine.txt"), b"x").unwrap();
        let e = check_every_side(&rcd, &f).unwrap_err().to_string();
        assert!(e.contains("mine.txt"), "{e}");
        std::fs::remove_file(root.join("Backups/Vault/.oortery/mine.txt")).unwrap();
        std::fs::write(root.join("local/.oortery/diary.txt"), b"x").unwrap();
        let e = check_every_side(&rcd, &f).unwrap_err().to_string();
        assert!(e.contains("diary.txt"), "{e}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Rev 6.7.3 item 8 with 1(a): when the copy of record is a whole bucket and the person turned
    /// snapshots on, the repository sits in that bucket's own `.oortery/restic`. The cloud check that
    /// runs before the next update must accept it (and still refuse anything of the person's there).
    #[test]
    fn a_whole_bucket_record_with_snapshots_passes_the_check_on_the_next_update() {
        let root = std::env::temp_dir().join(format!("oort-bucket-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let record = CloudCfg {
            remote: "s3".into(),
            path: "Photos".into(),
            copy_only: false,
            record: true,
        };
        let bare_bucket_list = serde_json::json!({ "Root": "", "Features": { "BucketBased": true, "BucketBasedRootOK": true } });
        let (repo, inside) = snapshot_path_and_inside(&record, &bare_bucket_list);
        assert!(
            inside && repo.starts_with("Photos/.oortery/restic/"),
            "{repo}"
        );
        // What the bucket holds after a first run, a snapshot and an update in progress elsewhere.
        std::fs::create_dir_all(root.join(&repo).join("data")).unwrap();
        std::fs::write(root.join(&repo).join("config"), b"").unwrap();
        let own = root.join("Photos/.oortery");
        std::fs::create_dir_all(own.join("archive/2026-12-19_120000")).unwrap();
        std::fs::write(own.join(ACCESS_MARKER), b"").unwrap();
        std::fs::write(own.join("updater.json"), b"{}").unwrap();
        std::fs::write(own.join("updater.json.a1b2c3d4.partial"), b"").unwrap();
        let rcd = DirList(root.clone());
        assert!(check_own_folder_cloud(&rcd, &record.fs()).is_ok());
        // The person's own file beside them is still refused.
        std::fs::write(own.join("notes.txt"), b"mine").unwrap();
        let e = check_own_folder_cloud(&rcd, &record.fs())
            .unwrap_err()
            .to_string();
        assert!(e.contains("notes.txt") && !e.contains("restic"), "{e}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn jobs_touching_a_shared_folder_are_refused() {
        let f = vec![folder()];
        let mk = |src: Endpoint, dst: Endpoint| Job {
            id: "j".into(),
            name: "j".into(),
            src,
            dst,
            mode: SyncMode::Mirror,
            schedule: Schedule::default(),
            last_run: None,
            at: None,
        };
        assert!(job_overlap(
            &mk(
                Endpoint::local("/home/u/Vault/sub"),
                Endpoint::remote("x", "y")
            ),
            &f
        )
        .is_some());
        assert!(job_overlap(
            &mk(Endpoint::local("/home/u"), Endpoint::remote("x", "y")),
            &f
        )
        .is_some());
        assert!(job_overlap(
            &mk(Endpoint::local("/data"), Endpoint::remote("a", "Vault")),
            &f
        )
        .is_some());
        assert!(job_overlap(
            &mk(Endpoint::local("/data"), Endpoint::remote("a", "Other")),
            &f
        )
        .is_none());
        assert!(job_overlap(
            &mk(
                Endpoint::local("/home/u/Vaultish"),
                Endpoint::remote("x", "y")
            ),
            &f
        )
        .is_none());
    }
}
