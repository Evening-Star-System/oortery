//! One app session's bookkeeping around the engine: the ledger session, the fs string Oortery uses for
//! each remote, recording what rclone reports, and the clean close that may switch the cache root.

use crate::ledger::{self, Observation};
use crate::pending::{self, MountCheck};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

/// This process's session id (random, stable for the process).
pub fn session_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(ledger::new_session_id)
}

/// The fs string Oortery mounts and checks `name` with: inside its landing root when one is set.
pub fn fs_for(name: &str) -> String {
    match crate::roots::get(name).filter(|r| !r.is_empty()) {
        Some(root) => format!("{name}:{root}"),
        None => format!("{name}:"),
    }
}

/// Start this session in the ledger for the configured remotes (see `Ledger::begin_session`).
pub fn start(remote_names: &[String]) -> anyhow::Result<()> {
    let remotes: Vec<(String, String)> = remote_names
        .iter()
        .map(|n| (n.clone(), fs_for(n)))
        .collect();
    let mut l = ledger::load();
    l.begin_session(session_id(), &remotes);
    ledger::save(&l)
}

/// What a mount check says, as a ledger observation.
pub fn observation_of(check: &MountCheck) -> Observation {
    match check {
        MountCheck::Known(s) if s.is_idle() => Observation::Drained { cache_path: None },
        MountCheck::Known(s) => Observation::Waiting {
            files: s.queued.len(),
            bytes: s.bytes(),
            cache_path: None,
        },
        MountCheck::Unknown { why, .. } => Observation::Unknown { why: why.clone() },
    }
}

/// Record a set of checks in the ledger (writes only when something changed). Mounted fs strings are
/// marked used.
pub fn record_checks(checks: &[MountCheck]) {
    let now = crate::now_unix();
    let _ = ledger::update(|l| {
        let mut changed = false;
        for c in checks {
            let fs = match c {
                MountCheck::Known(s) => ledger_key(s),
                MountCheck::Unknown { mount_point, .. } => match serve_fs(mount_point) {
                    Some(fs) => fs.to_string(),
                    None => continue,
                },
            };
            changed |= l.mark_used(&fs);
            changed |= l.observe(&fs, &observation_of(c), session_id(), now);
        }
        changed
    });
}

/// The ledger key for a mount: the fs Oortery mounted it with. rclone reports an alias remote's mount
/// by its resolved target (`mount/listmounts`), which is not the remote's name; Oortery mounts every
/// remote at a folder named after it, so the name comes from the mount point then.
pub fn ledger_key(s: &pending::MountState) -> String {
    if ledger::name_of(&s.fs) == s.name {
        s.fs.clone()
    } else {
        fs_for(&s.name)
    }
}

/// Record one serve-check answer.
pub fn record_serve_check(fs: &str, check: &pending::ServeCheck) {
    let now = crate::now_unix();
    let obs = check.pending.observation(check.cache_path.clone());
    let _ = ledger::update(|l| l.observe(fs, &obs, session_id(), now));
}

/// Serve VFSes show up among mount checks under this pseudo mount point, so Activity, the tray and
/// the quit dialog treat their uploads like a mount's.
pub fn serve_point(fs: &str) -> String {
    format!("serve:{fs}")
}

/// The fs of a pseudo mount point made by `serve_point`.
pub fn serve_fs(point: &str) -> Option<&str> {
    point.strip_prefix("serve:")
}

/// Check every running server (serve-checks still finishing uploads) like a mount.
pub fn check_serves(port: u16) -> anyhow::Result<Vec<MountCheck>> {
    let serves = pending::list_serves(port)?;
    Ok(serves
        .into_iter()
        .map(|(_, fs)| {
            let name = ledger::name_of(&fs).to_string();
            match pending::ask_vfs(port, &fs) {
                Ok((queued, _stats)) => MountCheck::Known(pending::MountState {
                    mount_point: serve_point(&fs),
                    fs,
                    name,
                    queued,
                    writers: 0,
                }),
                Err(e) => MountCheck::Unknown {
                    mount_point: serve_point(&fs),
                    name,
                    why: e.to_string(),
                },
            }
        })
        .collect())
}

/// What `close` found.
#[derive(Clone, Debug, Default)]
pub struct CloseReport {
    pub engine_ok: bool,
    /// The cache root switched to, when this quit decided the switch.
    pub switched_to: Option<PathBuf>,
    /// Why the root did not switch (empty when it did or was already switched).
    pub held_by: Vec<String>,
}

const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

/// The orderly part of quitting, run on a worker while the engine still answers: a last authoritative
/// check of every mount and server (recorded in the ledger), then rclone unmounts everything and stops
/// every server, then, if rclone's vfs/list is empty and the ledger has no blockers, the next start uses
/// Oortery's own cache root. The caller then stops the engine and calls `end`.
pub fn close(port: u16) -> CloseReport {
    let now = crate::now_unix();
    let mut report = CloseReport::default();
    let mounts = pending::check_mounts(port);
    let serves = check_serves(port);
    report.engine_ok = mounts.is_ok() && serves.is_ok();
    let mut checks = mounts.unwrap_or_default();
    checks.extend(serves.unwrap_or_default());
    record_checks(&checks);
    let writers_seen = checks
        .iter()
        .any(|c| matches!(c, MountCheck::Known(s) if s.writers > 0));
    if report.engine_ok {
        let _ = crate::engine::rc_at_timeout(
            port,
            "mount/unmountall",
            serde_json::json!({}),
            CLOSE_TIMEOUT,
        );
        let _ = crate::engine::rc_at_timeout(
            port,
            "serve/stopall",
            serde_json::json!({}),
            CLOSE_TIMEOUT,
        );
    }
    let vfs_list_empty = report.engine_ok && pending::list_vfses(port).is_ok_and(|v| v.is_empty());
    let l = ledger::load();
    let blockers = l.blockers();
    let facts = crate::cachedir::QuitFacts {
        engine_ok: report.engine_ok,
        vfs_list_empty,
        writers_seen,
        blockers: blockers.len(),
        already_switched: crate::cachedir::recorded_root().is_some(),
    };
    if crate::cachedir::should_switch(&facts) {
        let from = crate::engine::rc_at_timeout(
            port,
            "config/paths",
            serde_json::json!({}),
            CLOSE_TIMEOUT,
        )
        .ok()
        .and_then(|v| v.get("cache").and_then(|c| c.as_str()).map(PathBuf::from));
        if let Ok(root) = crate::cachedir::record_switch(from, now) {
            report.switched_to = Some(root);
        }
    } else if !facts.already_switched {
        if !report.engine_ok {
            report
                .held_by
                .push("the engine did not answer at quit".into());
        }
        if !vfs_list_empty && report.engine_ok {
            report
                .held_by
                .push("something was still open in a cloud folder at quit".into());
        }
        if writers_seen {
            report
                .held_by
                .push("a file was still being written at quit".into());
        }
        report.held_by.extend(
            blockers
                .into_iter()
                .map(|(fs, why)| format!("{}: {why}", shown(&fs))),
        );
    }
    report
}

/// How a ledger key reads to a person: the bare remote name for `name:`, the fs otherwise.
fn shown(fs: &str) -> &str {
    fs.strip_suffix(':')
        .filter(|n| !n.contains(':'))
        .unwrap_or(fs)
}

/// Record an orderly exit (after the engine stopped). Never called on a crash.
pub fn end() {
    let _ = ledger::update(|l| {
        l.end_session(session_id());
        true
    });
}

/// Lines for the diagnostics export: where the upload cache is and what keeps it from moving.
pub fn engine_lines() -> Vec<String> {
    let mut lines = Vec::new();
    match crate::cachedir::recorded_root() {
        Some(s) => lines.push(format!(
            "Upload cache: {} (Oortery's own)",
            s.root.display()
        )),
        None => {
            lines.push(
                "Upload cache: rclone's default folder (shared with any rclone you run yourself)"
                    .into(),
            );
            let held = ledger::load().blockers();
            if held.is_empty() {
                lines.push("It moves to Oortery's own folder at the next clean quit.".into());
            } else {
                lines.push(
                    "It moves to Oortery's own folder once nothing is waiting. Waiting on:".into(),
                );
                lines.extend(
                    held.into_iter()
                        .map(|(fs, why)| format!("  {}: {why}", shown(&fs))),
                );
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alias_mount_is_recorded_under_its_remote_name() {
        let alias = pending::MountState {
            mount_point: "/home/x/Oortery/Cloud".into(),
            fs: "/srv/target".into(),
            name: "Cloud".into(),
            queued: vec![],
            writers: 0,
        };
        assert!(ledger_key(&alias).starts_with("Cloud:"));
        let plain = pending::MountState {
            fs: "Cloud:films".into(),
            ..alias
        };
        assert_eq!(ledger_key(&plain), "Cloud:films");
    }

    #[test]
    fn serve_points_round_trip_and_checks_become_observations() {
        assert_eq!(
            serve_fs(&serve_point("Internxt:Movies")),
            Some("Internxt:Movies")
        );
        assert_eq!(serve_fs("/home/x/Oortery/Internxt"), None);
        let idle = MountCheck::Known(pending::MountState {
            mount_point: "/m/x".into(),
            fs: "x:".into(),
            name: "x".into(),
            queued: vec![],
            writers: 0,
        });
        assert_eq!(
            observation_of(&idle),
            Observation::Drained { cache_path: None }
        );
        let unk = MountCheck::Unknown {
            mount_point: "/m/x".into(),
            name: "x".into(),
            why: "timeout".into(),
        };
        assert_eq!(
            observation_of(&unk),
            Observation::Unknown {
                why: "timeout".into()
            }
        );
    }
}
