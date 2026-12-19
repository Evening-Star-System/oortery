//! The saved Shared folders and the glue that turns one into a run (multi-device-sync S9/S10):
//! `<config dir>/shared.json` holds what the person chose (folder, devices, clouds, which cloud is
//! the copy of record, Two-way or Copy only); `<data dir>/shared/<id>/` holds what Oortery keeps
//! between runs (bisync's workdir and listings, the filters file, lease staging). Nothing here is
//! tied to a provider: a cloud is a configured rclone remote plus a path.

use crate::cloudlink::{Caps, Link, Mode};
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

    /// `<remote>:<parent>/.oortery-archive/<leaf>` (the root of this cloud's dated archives).
    pub fn archive_root(&self) -> String {
        let p = self.path.trim_matches('/');
        match p.rsplit_once('/') {
            Some((parent, leaf)) => format!("{}:{parent}/.oortery-archive/{leaf}", self.remote),
            None => format!("{}:.oortery-archive/{p}", self.remote),
        }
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

    /// `<local parent>/.oortery-archive/<folder name>` (bisync backupDir1 root, set-aside files).
    pub fn local_archive_root(&self) -> PathBuf {
        let p = Path::new(&self.local_path);
        let name = p.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        p.parent()
            .unwrap_or(Path::new("/"))
            .join(".oortery-archive")
            .join(name)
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
    fn archives_sit_beside_each_copy() {
        let f = folder();
        assert_eq!(
            f.clouds[0].archive_root(),
            "b:Backups/.oortery-archive/Vault"
        );
        assert_eq!(f.clouds[1].archive_root(), "a:.oortery-archive/Vault");
        assert_eq!(
            f.local_archive_root(),
            PathBuf::from("/home/u/.oortery-archive/Vault")
        );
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
