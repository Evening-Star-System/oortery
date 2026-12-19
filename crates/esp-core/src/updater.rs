//! The updater run (multi-device-sync design steps 3 and 5): ONE computer keeps every cloud of a
//! Shared folder in step. A lease file in each cloud's archive folder says which computer that is;
//! it is read and written as a single object (rc operations/copyfile), never inferred from a
//! listing. Each run: lease check, Syncthing settled, folder paused, one cloud at a time (record
//! first) with the guards and a stall watchdog, then the folder is ALWAYS resumed and rescanned.

use crate::cloudlink::{Link, Mode};
use crate::linkguard::{self, Guard};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{Duration, Instant};

/// A lease without a successful run for this long may be taken without the person's yes.
pub const LEASE_STALE_S: i64 = 7 * 24 * 3600;
/// No transfer progress for this long stops a cloud's run (design step 3, audit rev 6.5).
pub const STALL_S: u64 = 15 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Lease {
    pub device_id: String,
    pub device_name: String,
    pub token: String,
    /// Unix seconds when this device took the lease.
    pub since: i64,
    /// Unix seconds of this device's last successful run, if any.
    #[serde(default)]
    pub last_ok: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LeaseDecision {
    /// This device holds the lease: run.
    Mine,
    /// Nobody holds it yet: this device may take it.
    Free,
    /// Another device holds it and is active: stand down.
    Other { name: String },
    /// Another device holds it but has not completed a run for LEASE_STALE_S: may take it, disclosed.
    Stale { name: String },
}

pub fn decide(lease: Option<&Lease>, me: &str, now: i64) -> LeaseDecision {
    match lease {
        None => LeaseDecision::Free,
        Some(l) if l.device_id == me => LeaseDecision::Mine,
        Some(l) => {
            let active = l.last_ok.unwrap_or(l.since);
            if now - active >= LEASE_STALE_S {
                LeaseDecision::Stale {
                    name: l.device_name.clone(),
                }
            } else {
                LeaseDecision::Other {
                    name: l.device_name.clone(),
                }
            }
        }
    }
}

/// Tracks transfer progress samples and says when a run has made no progress for `limit`.
pub struct StallWatch {
    limit: Duration,
    last: Option<(i64, i64)>,
    since: Instant,
}

impl StallWatch {
    pub fn new(limit: Duration) -> StallWatch {
        StallWatch {
            limit,
            last: None,
            since: Instant::now(),
        }
    }

    /// Feed one sample (bytes moved, checks done); true when nothing changed for `limit`.
    pub fn stalled(&mut self, bytes: i64, checks: i64, now: Instant) -> bool {
        if self.last != Some((bytes, checks)) {
            self.last = Some((bytes, checks));
            self.since = now;
            return false;
        }
        now.duration_since(self.since) >= self.limit
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `<cloud parent>:.oortery-archive/<folder>` split into (fs, remote) for copyfile.
fn lease_location(link: &Link) -> (String, String) {
    // cloud_archive is ".../.oortery-archive/<folder>/<stamp>"; the lease sits one level up.
    let base = link
        .cloud_archive
        .rsplit_once('/')
        .map(|(b, _)| b)
        .unwrap_or(&link.cloud_archive);
    match base.rsplit_once('/') {
        Some((fs, leaf)) => (fs.to_string(), format!("{leaf}/updater.json")),
        None => (base.to_string(), "updater.json".to_string()),
    }
}

/// Read the lease as one object (no listing). None when it does not exist yet.
pub fn read_lease(
    rcd: &crate::engine::Rcd,
    link: &Link,
    scratch: &std::path::Path,
) -> Result<Option<Lease>> {
    let (fs, remote) = lease_location(link);
    std::fs::create_dir_all(scratch)?;
    let local = scratch.join("lease-read.json");
    let _ = std::fs::remove_file(&local);
    let r = rcd.rc(
        "operations/copyfile",
        json!({ "srcFs": fs, "srcRemote": remote, "dstFs": scratch.to_string_lossy(), "dstRemote": "lease-read.json" }),
    );
    match r {
        Ok(_) => {
            let s = std::fs::read_to_string(&local)?;
            Ok(Some(
                serde_json::from_str(&s).context("the lease file is not readable")?,
            ))
        }
        Err(e) if e.to_string().contains("not found") => Ok(None),
        Err(e) => Err(e).context("reading the updater lease"),
    }
}

pub fn write_lease(
    rcd: &crate::engine::Rcd,
    link: &Link,
    lease: &Lease,
    scratch: &std::path::Path,
) -> Result<()> {
    let (fs, remote) = lease_location(link);
    std::fs::create_dir_all(scratch)?;
    std::fs::write(
        scratch.join("lease-write.json"),
        serde_json::to_vec_pretty(lease)?,
    )?;
    rcd.rc(
        "operations/copyfile",
        json!({ "srcFs": scratch.to_string_lossy(), "srcRemote": "lease-write.json", "dstFs": fs, "dstRemote": remote }),
    )
    .context("writing the updater lease")?;
    Ok(())
}

/// Take the lease: write it with a fresh token, wait, read it back by object, and keep it only if
/// our token is still there (the last writer wins; the other device stands down).
pub fn take_lease(
    rcd: &crate::engine::Rcd,
    link: &Link,
    me: (&str, &str),
    scratch: &std::path::Path,
    settle: Duration,
) -> Result<bool> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).map_err(|e| anyhow::anyhow!("random token: {e}"))?;
    let token: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let lease = Lease {
        device_id: me.0.into(),
        device_name: me.1.into(),
        token: token.clone(),
        since: unix_now(),
        last_ok: None,
    };
    write_lease(rcd, link, &lease, scratch)?;
    std::thread::sleep(settle);
    Ok(read_lease(rcd, link, scratch)?
        .map(|l| l.token == token)
        .unwrap_or(false))
}

/// What happened to one cloud in a run.
#[derive(Debug, Clone, PartialEq)]
pub enum CloudOutcome {
    Done,
    StoodDown { holder: String },
    ListingLagged(Vec<String>),
    NamesLost(Vec<String>),
    Stalled,
    Failed(String),
}

/// Run one cloud: lease, guard, the job with a stall watchdog, guard. Never pauses/resumes Syncthing
/// itself (the caller does that around all clouds, so resume always happens).
pub fn run_cloud(
    rcd: &crate::engine::Rcd,
    link: &Link,
    mode: Mode,
    me: (&str, &str),
    state: &mut LinkState,
    scratch: &std::path::Path,
    stall: Duration,
) -> CloudOutcome {
    match read_lease(rcd, link, scratch) {
        Ok(l) => match decide(l.as_ref(), me.0, unix_now()) {
            LeaseDecision::Mine => {}
            LeaseDecision::Free => {
                match take_lease(rcd, link, me, scratch, Duration::from_secs(10)) {
                    Ok(true) => {}
                    Ok(false) => {
                        return CloudOutcome::StoodDown {
                            holder: "another computer".into(),
                        }
                    }
                    Err(e) => return CloudOutcome::Failed(e.to_string()),
                }
            }
            LeaseDecision::Other { name } | LeaseDecision::Stale { name } => {
                return CloudOutcome::StoodDown { holder: name }
            }
        },
        Err(e) => return CloudOutcome::Failed(e.to_string()),
    }
    if mode == Mode::TwoWay {
        if let Some(l2) = &state.listing2 {
            match linkguard::read_listing_file(l2)
                .and_then(|t| linkguard::before_run(rcd, &link.cloud, &t))
            {
                Ok(Guard::Ok) => {}
                Ok(Guard::ListingLagged(n)) => return CloudOutcome::ListingLagged(n),
                Ok(other) => return CloudOutcome::Failed(format!("{other:?}")),
                Err(e) => return CloudOutcome::Failed(e.to_string()),
            }
        }
    }
    let group = format!("shared-{}", state.key);
    let mut params = match mode {
        Mode::TwoWay => link.bisync_params(None, false, None),
        Mode::CopyOnly => link.copy_only_params(false),
    };
    params["_async"] = json!(true);
    params["_group"] = json!(group);
    let cmd = if mode == Mode::TwoWay {
        "sync/bisync"
    } else {
        "sync/sync"
    };
    let jobid = match rcd
        .rc(cmd, params)
        .ok()
        .and_then(|r| r.get("jobid").and_then(|v| v.as_i64()))
    {
        Some(j) => j,
        None => return CloudOutcome::Failed("the engine did not start the run".into()),
    };
    let mut watch = StallWatch::new(stall);
    let result = loop {
        std::thread::sleep(Duration::from_millis(500));
        let st = match rcd.job_status(jobid) {
            Ok(s) => s,
            Err(e) => break Err(e.to_string()),
        };
        if st.finished {
            break if st.success { Ok(()) } else { Err(st.error) };
        }
        let stats = rcd
            .rc("core/stats", json!({ "group": group }))
            .unwrap_or_default();
        let bytes = stats.get("bytes").and_then(|v| v.as_i64()).unwrap_or(0);
        let checks = stats.get("checks").and_then(|v| v.as_i64()).unwrap_or(0);
        if watch.stalled(bytes, checks, Instant::now()) {
            let _ = rcd.rc("job/stop", json!({ "jobid": jobid }));
            return CloudOutcome::Stalled;
        }
    };
    if let Err(e) = result {
        return CloudOutcome::Failed(e);
    }
    if mode == Mode::TwoWay {
        // The reply of an async job is in job/status output.
        if let Ok(v) = rcd.rc("job/status", json!({ "jobid": jobid })) {
            let out = v.get("output").cloned().unwrap_or_default();
            state.listing1 = out
                .get("listing1")
                .and_then(|s| s.as_str())
                .map(String::from)
                .or(state.listing1.take());
            state.listing2 = out
                .get("listing2")
                .and_then(|s| s.as_str())
                .map(String::from)
                .or(state.listing2.take());
        }
        if let Some(l1) = &state.listing1 {
            match linkguard::read_listing_file(l1)
                .and_then(|t| linkguard::after_run(rcd, &link.cloud, &t))
            {
                Ok(Guard::Ok) => {}
                Ok(Guard::NamesLost(n)) => return CloudOutcome::NamesLost(n),
                Ok(other) => return CloudOutcome::Failed(format!("{other:?}")),
                Err(e) => return CloudOutcome::Failed(e.to_string()),
            }
        }
    }
    if let Ok(Some(mut l)) = read_lease(rcd, link, scratch) {
        if l.device_id == me.0 {
            l.last_ok = Some(unix_now());
            let _ = write_lease(rcd, link, &l, scratch);
        }
    }
    CloudOutcome::Done
}

/// Per-link memory between runs (bisync's listing paths), kept in Oortery's data folder.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LinkState {
    pub key: String,
    pub listing1: Option<String>,
    pub listing2: Option<String>,
}

/// Wait (bounded) until Syncthing reports the folder settled after a forced scan.
pub fn wait_settled(rest: &crate::st_rest::StRest, folder: &str, limit: Duration) -> Result<()> {
    rest.scan(folder)?;
    let deadline = Instant::now() + limit;
    let mut since = 0i64;
    loop {
        let s = rest.folder_status(folder)?;
        if !s.error.is_empty() {
            bail!("Syncthing reports a problem with this folder: {}", s.error);
        }
        if s.pull_errors > 0 {
            bail!("{} files cannot sync on this device yet", s.pull_errors);
        }
        if s.settled() {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("the folder is still syncing between devices; the clouds will update when it settles");
        }
        // Long-poll the documented events instead of hammering db/status.
        if let Ok(ev) = rest.events(since, &["StateChanged", "FolderSummary"], 10) {
            if let Some(last) = ev.last() {
                since = last.id;
            }
        }
    }
}

/// One full updater run over a Shared folder: settle, pause, every cloud (record first), and the
/// folder ALWAYS resumed and rescanned, whatever happened.
pub fn run(
    st: &crate::p2p::Syncthingd,
    rcd: &crate::engine::Rcd,
    folder_id: &str,
    clouds: &mut [(Link, Mode, LinkState)],
    me: (&str, &str),
    scratch: &std::path::Path,
) -> Result<Vec<CloudOutcome>> {
    let rest = st.rest();
    wait_settled(&rest, folder_id, Duration::from_secs(600))?;
    let marker = scratch.join(format!("paused-{folder_id}"));
    std::fs::create_dir_all(scratch)?;
    std::fs::write(&marker, b"")?;
    st.set_folder_paused(folder_id, true)?;
    let outcomes: Vec<CloudOutcome> = clouds
        .iter_mut()
        .map(|(link, mode, state)| {
            run_cloud(
                rcd,
                link,
                *mode,
                me,
                state,
                scratch,
                Duration::from_secs(STALL_S),
            )
        })
        .collect();
    let resumed = st.set_folder_paused(folder_id, false);
    let _ = rest.scan(folder_id);
    resumed.context("resuming the shared folder after the cloud run")?;
    let _ = std::fs::remove_file(&marker);
    Ok(outcomes)
}

/// At start: resume every folder a previous run paused and never resumed (a crash or kill mid-run).
/// Returns the folder ids it resumed so the app can say so.
pub fn recover_paused(st: &crate::p2p::Syncthingd, scratch: &std::path::Path) -> Vec<String> {
    let mut done = Vec::new();
    let Ok(rd) = std::fs::read_dir(scratch) else {
        return done;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(id) = name.strip_prefix("paused-") {
            if st.set_folder_paused(id, false).is_ok() {
                let _ = st.rest().scan(id);
                let _ = std::fs::remove_file(e.path());
                done.push(id.to_string());
            }
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(id: &str, since: i64, last_ok: Option<i64>) -> Lease {
        Lease {
            device_id: id.into(),
            device_name: format!("{id}-pc"),
            token: "t".into(),
            since,
            last_ok,
        }
    }

    #[test]
    fn lease_decisions() {
        let now = 1_000_000_000;
        assert_eq!(decide(None, "me", now), LeaseDecision::Free);
        assert_eq!(
            decide(Some(&lease("me", 0, None)), "me", now),
            LeaseDecision::Mine
        );
        assert_eq!(
            decide(Some(&lease("b", now - 60, Some(now - 30))), "me", now),
            LeaseDecision::Other {
                name: "b-pc".into()
            }
        );
        assert_eq!(
            decide(Some(&lease("b", 0, Some(now - LEASE_STALE_S))), "me", now),
            LeaseDecision::Stale {
                name: "b-pc".into()
            }
        );
    }

    #[test]
    fn stall_watch_needs_no_change_for_the_whole_limit() {
        let t0 = Instant::now();
        let mut w = StallWatch::new(Duration::from_secs(10));
        assert!(!w.stalled(0, 0, t0));
        assert!(!w.stalled(0, 0, t0 + Duration::from_secs(9)));
        assert!(
            !w.stalled(5, 0, t0 + Duration::from_secs(9)),
            "progress resets the clock"
        );
        assert!(!w.stalled(5, 0, t0 + Duration::from_secs(18)));
        assert!(w.stalled(5, 0, t0 + Duration::from_secs(19)));
    }

    #[test]
    fn lease_sits_beside_the_dated_archive_folders() {
        let l = Link {
            local: "/l".into(),
            cloud: "cloud:Vault".into(),
            local_archive: "/a/Vault/s".into(),
            cloud_archive: "cloud:.oortery-archive/Vault/2026-12-19_120000".into(),
            filters_file: String::new(),
            workdir: String::new(),
            max_delete_pct: 20,
            caps: Default::default(),
        };
        assert_eq!(
            lease_location(&l),
            ("cloud:.oortery-archive".into(), "Vault/updater.json".into())
        );
    }
}

/// What a verify (`operations/check`) found between the updater's folder and one cloud.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VerifyReport {
    pub differ: Vec<String>,
    pub missing_in_cloud: Vec<String>,
    pub missing_here: Vec<String>,
    pub errors: Vec<String>,
}

impl VerifyReport {
    pub fn clean(&self) -> bool {
        self.differ.is_empty()
            && self.missing_in_cloud.is_empty()
            && self.missing_here.is_empty()
            && self.errors.is_empty()
    }
}

/// Monthly (and on demand) verify: rclone's own `check`, downloading where the cloud has no hash.
pub fn verify(rcd: &crate::engine::Rcd, link: &Link) -> Result<VerifyReport> {
    let v = rcd.rc(
        "operations/check",
        json!({
            "srcFs": link.local,
            "dstFs": link.cloud,
            "download": link.caps.hashes.is_empty(),
            "_filter": { "FilterRule": crate::cloudlink::FILTER_LINES },
        }),
    );
    // check returns an error when files differ; its report is still wanted, so read both shapes.
    let v = match v {
        Ok(v) => v,
        Err(e) => return Err(e).context("checking the cloud copy"),
    };
    let arr = |k: &str| -> Vec<String> {
        v.get(k)
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    Ok(VerifyReport {
        differ: arr("differ"),
        missing_in_cloud: arr("missingOnDst"),
        missing_here: arr("missingOnSrc"),
        errors: arr("error"),
    })
}

/// "Let this computer update the clouds": the person confirmed, so take every cloud's lease even
/// from another holder. Returns, per cloud, whether this device now holds it.
pub fn hand_over(
    rcd: &crate::engine::Rcd,
    links: &[Link],
    me: (&str, &str),
    scratch: &std::path::Path,
    settle: Duration,
) -> Vec<Result<bool>> {
    links
        .iter()
        .map(|l| take_lease(rcd, l, me, scratch, settle))
        .collect()
}
