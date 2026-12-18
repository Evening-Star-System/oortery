//! A small local record of when each sync/backup last SUCCEEDED, kept apart from the job
//! definitions on purpose. The Overview's "are we protected?" verdict must come from real
//! outcomes, not from when a run was merely dispatched (a scheduled backup stamps its attempt
//! time before it finishes, so trusting that would claim protection for a backup that failed).
//!
//! Scheduling cadence still uses each job's `last_run` (last attempt); only the health read uses
//! these success times. Run history is machine-local, so it lives here rather than on the `Job`,
//! which also keeps an exported setup free of per-machine timestamps.

use crate::jobs::{config_dir, now_unix};
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Path to the run-success store: `<config dir>/runs.json`.
fn runs_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("runs.json"))
}

/// Load the whole map. A missing or unreadable store reads as empty (this is a best-effort
/// convenience record, never a source of truth that should fail a run).
fn load() -> BTreeMap<String, i64> {
    runs_path()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save(map: &BTreeMap<String, i64>) -> Result<()> {
    let path = runs_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_vec_pretty(map)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// The map key for a run target. `kind` is "sync" or "backup".
fn key(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}

/// Record that `kind`/`id` succeeded now.
pub fn record_success(kind: &str, id: &str) -> Result<()> {
    let mut map = load();
    map.insert(key(kind, id), now_unix());
    save(&map)
}

/// The Unix time `kind`/`id` last succeeded, if it ever has.
pub fn last_success(kind: &str, id: &str) -> Option<i64> {
    load().get(&key(kind, id)).copied()
}

// --- Last-outcome store (ok OR failed, and when) ---------------------------------------------------
//
// The success store above answers "are we protected?" and so records only successes. The UI also
// wants to show the LAST outcome on each row even when it failed, so this parallel store records both,
// kept in its own file so the health read is never affected.

/// The last run (or verify) outcome for a job: whether it succeeded, and when (Unix seconds).
/// `warning` marks a run that succeeded with something the user should see (a backup that could not
/// read some files): it counts as a run, but is not shown as a clean green success.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct Outcome {
    pub ts: i64,
    pub ok: bool,
    #[serde(default)]
    pub warning: bool,
}

fn outcomes_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("outcomes.json"))
}

fn load_outcomes() -> BTreeMap<String, Outcome> {
    outcomes_path()
        .ok()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Record the last outcome for `kind`/`id` as of now. `kind` is "sync", "backup", or "verify".
/// Best-effort: a write failure is swallowed, never failing the run it describes.
pub fn record_outcome(kind: &str, id: &str, ok: bool) {
    store_outcome(kind, id, ok, false);
}

/// Record a run that succeeded with a warning (it counts as a run, shown as a warning, not green).
pub fn record_warning(kind: &str, id: &str) {
    store_outcome(kind, id, true, true);
}

fn store_outcome(kind: &str, id: &str, ok: bool, warning: bool) {
    let mut map = load_outcomes();
    map.insert(
        key(kind, id),
        Outcome {
            ts: now_unix(),
            ok,
            warning,
        },
    );
    if let Ok(path) = outcomes_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_vec_pretty(&map) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &json).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

/// The last recorded outcome for `kind`/`id`, if any.
pub fn last_outcome(kind: &str, id: &str) -> Option<Outcome> {
    load_outcomes().get(&key(kind, id)).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_reads_back_success() {
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("oortery-runlog-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        let _ = std::fs::remove_dir_all(&dir);

        // Nothing recorded yet.
        assert!(last_success("backup", "photos").is_none());
        // Record one success and read it back.
        record_success("backup", "photos").unwrap();
        let ts = last_success("backup", "photos").expect("recorded");
        assert!(ts > 0);
        // A different id, and a different kind with the same id, stay independent.
        assert!(last_success("backup", "docs").is_none());
        assert!(last_success("sync", "photos").is_none());

        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn records_and_reads_back_outcomes() {
        let _env = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("oortery-outcomes-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &dir);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(last_outcome("sync", "a").is_none());
        // A success and a failure read back with the right flag.
        record_outcome("sync", "a", true);
        record_outcome("backup", "b", false);
        assert!(last_outcome("sync", "a").unwrap().ok);
        assert!(!last_outcome("backup", "b").unwrap().ok);
        assert!(last_outcome("sync", "a").unwrap().ts > 0);
        // A later outcome overwrites the earlier one.
        record_outcome("sync", "a", false);
        assert!(!last_outcome("sync", "a").unwrap().ok);
        // A warning run counts as ok but is flagged; a plain outcome clears the flag.
        record_warning("backup", "b");
        let w = last_outcome("backup", "b").unwrap();
        assert!(w.ok && w.warning);
        record_outcome("backup", "b", true);
        assert!(!last_outcome("backup", "b").unwrap().warning);
        // An outcomes file written before the flag existed still loads.
        let old: Outcome = serde_json::from_str(r#"{"ts":5,"ok":true}"#).unwrap();
        assert!(old.ok && !old.warning);
        // The outcome store does not touch the success store.
        assert!(last_success("sync", "a").is_none());

        std::env::remove_var("XDG_CONFIG_HOME");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
